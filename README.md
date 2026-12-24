# compress-pdf

Compress, join and split PDF files. Fast, with nothing else to install. Requires Node.js 20 or newer.

## Installation

```sh
npm install compress-pdf
```

It works on Linux (x64 and arm64, glibc 2.31 or newer, or musl), macOS (x64 and arm64), and Windows (x64 and arm64). The engine is written in Rust and runs inside the Node process.

The 618-page scan in `examples` goes from 20.7 MB to 8.0 MB in about 3 seconds on a desktop computer.

Coming from 0.7 or older? See [Moving from Ghostscript](#moving-from-ghostscript).

## Usage

```ts
import { compress } from 'compress-pdf';

const result = await compress('input.pdf', {
  output: 'compressed.pdf',
});
```

`result` includes:

- `originalSize` and `compressedSize`, in bytes
- `compressionRatio`, `compressedSize / originalSize` (`0.65` means the file is 35% smaller)
- `duration`, in milliseconds
- `output`, the absolute path written

## Options

| Option                           | Description                                                                                                                                          |
| -------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------- |
| `resolution`                     | `screen`, `ebook`, `printer`, `prepress`, `default`, or `auto`. Default: `ebook`.                                                                    |
| `compatibilityLevel`             | PDF version of the output, from `1.4` to `2.0`. Default: the version of the input, at least `1.5`.                                                   |
| `imageQuality`                   | Image DPI from `1` to `600`. Default: `100`. Black and white scans keep twice that, so text stays readable.                                          |
| `pdfPassword`                    | Password for a protected PDF.                                                                                                                        |
| `removePasswordAfterCompression` | Drop password protection from the output. Otherwise it is protected with `pdfPassword`: AES-256, or AES-128 with a `compatibilityLevel` under `1.7`. |
| `timeout`                        | How long to wait, in milliseconds. Default: `120000`. `0` means no limit.                                                                            |
| `signal`                         | `AbortSignal` that stops the wait.                                                                                                                   |
| `returnOriginalIfLarger`         | Keep the original PDF when the output is not smaller. Default: `false`.                                                                              |
| `output`                         | Path to write. The return value is metadata plus that absolute path.                                                                                 |
| `targetSize`                     | Max size in bytes. Tries up to 6 milder settings and returns the smallest if none fit.                                                               |
| `stripMetadata`                  | Clear title, author, subject, keywords, and creator. Default: `false`.                                                                               |
| `setMetadata`                    | Set `title`, `author`, `subject`, and `keywords`.                                                                                                    |
| `sanitize`                       | Clear all document info, including producer, dates, and XMP metadata. Links, forms, and annotations stay. Default: `false`.                          |
| `pages`                          | Pages to keep, from 1, such as `1-3,5`.                                                                                                              |

## Recipes

### Choose a preset

`analyze` reads the PDF. Pass `resolution: 'auto'` to compress with the preset that matches it.

```ts
import { analyze, compress } from 'compress-pdf';

const info = await analyze('scan.pdf');
await compress('scan.pdf', {
  resolution: 'auto',
  output: 'compressed.pdf',
});
```

- `scanned`: images and almost no fonts (no fonts, or fewer than one font for every ten images). `auto` uses `screen`.
- `vector`: fonts and no images. `auto` uses `printer`.
- `mixed`: everything else. `auto` uses `ebook`.
- `estimatedGain` is `0.6`, `0.3`, or `0.1`: a guess, not a measurement.
- With `targetSize`, the search starts at the preset `auto` picked. Omitting `resolution` still uses `ebook`.

### Merge files

Several PDFs are joined in order into one `output`.

```ts
await compress(['a.pdf', 'b.pdf'], { output: 'merged.pdf' });
```

`pages`, `resolution: 'auto'`, and `returnOriginalIfLarger` need a single PDF. One password is used for every file. Bookmarks, links, forms, and attachments are kept. Accessibility tags and page labels are not.

### Keep pages

`pages` keeps part of one PDF in the same compression pass.

```ts
await compress('input.pdf', {
  pages: '1-3,5',
  output: 'compressed.pdf',
});
```

`5-1` stays backwards. A page past the end is rejected. Bookmarks, accessibility tags, and page labels are dropped.

### Split

`split` writes one compressed file per page. `concurrency` is from 1 to 8. The default is the CPU count, capped at 4.

```ts
import { split } from 'compress-pdf';

const parts = await split('input.pdf', {
  output: 'pages/page-%d.pdf',
  pages: '2,1',
});
```

`%d` becomes the source page number. A repeated page is rejected. If one page fails, the others stop and every file from this split is removed.

### Fit a size

`targetSize` tries milder settings until the file fits.

```ts
await compress('input.pdf', {
  targetSize: 500_000,
  output: 'compressed.pdf',
});
```

It tries up to 6 times. If none fit, it returns the smallest. With `resolution: 'auto'`, the search starts from the preset `analyze` chose.

### Metadata

Clear or replace document info.

```ts
await compress('input.pdf', {
  sanitize: true,
  setMetadata: { title: 'Report', author: 'Ada' },
  output: 'compressed.pdf',
});
```

Producer and dates stay, unless you use `sanitize`. With `stripMetadata` or `sanitize`, a field omitted from `setMetadata` is cleared.

### Return a Buffer

Without `output`, the return value is the compressed PDF as a `Buffer`.

```ts
import { writeFile } from 'node:fs/promises';
import { compress } from 'compress-pdf';

const buffer = await compress('input.pdf');
await writeFile('compressed.pdf', buffer);
```

`buffer` is the native `ArrayBuffer` behind those bytes. The size fields are the same as an `output` result.

### Streams

`compress` accepts a `Uint8Array`, an `ArrayBuffer`, a Node.js stream, or a web stream. `compressStream` returns a Node.js stream of the finished PDF.

```ts
import { createReadStream } from 'node:fs';
import { compressStream } from 'compress-pdf';

const stream = await compressStream(createReadStream('input.pdf'));
```

The input is read to the end, and the stream starts only after compression ends. `compressStream` rejects `output`. With `returnOriginalIfLarger`, the stream can carry the original bytes.

## Errors

- Failures throw `CompressPdfError`.
- A damaged PDF is repaired when all of it is there. If a part is missing, it is rejected, so no page is lost without notice.
- A missing or wrong password is an error.
- `NaN` is rejected for `imageQuality` and `compatibilityLevel`.
- An empty byte view or an empty stream is rejected.

## CLI

```
npx compress-pdf --file input.pdf --output ./compressed.pdf

Required:
  -f, --file <path>             Repeat to join files in order. Use - for stdin
  -o, --output <path>           Use %d to write one file per page, or - for stdout

Options:
  --batch <directory>           Compress each PDF in that folder, without joining
  -r, --resolution <preset>     screen | ebook | printer | prepress | default | auto (default: ebook)
  --pages <list>                Pages to keep, such as 1-3,5
  --concurrency <n>             Pages at once when -o contains %d (1-8, default: CPU count, max 4)
  --compatibilityLevel <n>      PDF version, 1.4 to 2.0 (default: as in the input)
  --imageQuality <n>            Image resolution in DPI, 1-600 (default: 100)
  --pdfPassword <pass>          Password for a protected PDF. Prefer COMPRESS_PDF_PASSWORD
  --removePasswordAfterCompression
  --returnOriginalIfLarger      Keep the original PDF when compression is not smaller
  --targetSize <bytes>          Try milder settings until the file fits
  --stripMetadata               Clear title, author, subject, keywords, and creator
  --sanitize                    Clear document info, including the extra metadata block
  --title <text>                Set the compressed PDF title
  --author <text>               Set the compressed PDF author
  --subject <text>              Set the compressed PDF subject
  --keywords <text>             Set the compressed PDF keywords
  -h, --help
```

- An unknown flag exits with code 1 and prints the error plus the help text.
- Repeating `-f` joins files in order. `-f -` reads stdin once.
- An `-o` path that contains `%d` writes one file per page. `--concurrency` is accepted only in that case (1–8; default: CPU count, capped at 4).
- `-o -` writes the PDF to stdout and the summary to stderr. A library `output` of `'-'` is still a file named `-`.
- `--batch <directory>` compresses each PDF in that folder, not in subfolders, and does not join them. `-o` must be a different directory. One bad file does not stop the others. The command exits 1 if any file failed. `--batch` cannot be combined with `-f`, with `-o -`, or with `%d` in `-o`.

## HTTP adapters

Express, Fastify, and Next.js each have a handler. Install only the framework the app already uses. Importing `compress-pdf` does not load them.

- The request body is the PDF (`Content-Type: application/pdf`). The response is the compressed PDF, with `X-Original-Size`, `X-Compressed-Size`, and `X-Compression-Ratio`.
- `output` is rejected. Cancelling the request stops the wait. An error returns 500 with the message, without a stack or a filesystem path.
- Express uses the limit on `express.raw`. Fastify uses the route `bodyLimit`, or the limit passed to `Fastify()` when the route omits it. Next.js reads at most `bodyLimit` bytes and returns 413 past that. The Next.js default is 20 MiB.
- The Fastify route reads the `application/pdf` body itself, or uses the parser of the app when there is one. Another route in that app still receives 415 for `application/pdf`.
- The Next.js handler is for the App Router. `output` is rejected before the body is read.

```ts
import express from 'express';
import { compressPdf } from 'compress-pdf/express';

const app = express();

app.post(
  '/compress',
  express.raw({ type: 'application/pdf', limit: '20mb' }),
  compressPdf({ resolution: 'ebook' })
);
```

```ts
import Fastify from 'fastify';
import { compressPdf } from 'compress-pdf/fastify';

const app = Fastify();

app.post(
  '/compress',
  compressPdf({ resolution: 'ebook', bodyLimit: 20 * 1024 * 1024 })
);
```

```ts
import { compressPdf } from 'compress-pdf/next';

export const POST = compressPdf({ resolution: 'ebook' });
```

### Many requests at once

Other routes keep answering while PDFs are compressed. But one PDF already uses several CPU cores, so more PDFs at once wait longer and are not done sooner. The adapters have no limit on how many wait, and each one that waits keeps its body in memory. Set a limit in front of the route, before the body is read:

```ts
import { availableParallelism } from 'node:os';
import express, { type RequestHandler } from 'express';
import { compressPdf } from 'compress-pdf/express';

const app = express();
const max = availableParallelism() * 2;
let active = 0;

const limitActive: RequestHandler = (_req, res, next) => {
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

app.post(
  '/compress',
  limitActive,
  express.raw({ type: 'application/pdf', limit: '20mb' }),
  compressPdf({ resolution: 'ebook' })
);
```

- Do not use a short `timeout` as the limit. A PDF that has started is compressed to the end, so the CPU works for clients that already got an error.
- When the client does not need the PDF at once, put the work in a job queue and compress in separate workers.
- As an example, with 4 CPUs, this limit, and reports of 20 photos (5.7 MB), an API handled about 8 reports per second with a peak of 234 MB. Measure with your own PDFs.

## Limits

- The whole PDF is held in memory. A call uses about 1.5 to 3 times the size of its input, plus up to 256 MB for the images that are open at that moment. Large photos need the most.
- Lab, DeviceN, and JPEG 2000 images, and images with 2, 4, or 16 bits per sample, are kept as they are.
- Aborting or timing out ends your wait. A file that is already being compressed keeps its thread until it ends.
- A digital signature is not valid after compression, because the file changes.

### Environment variables

| Variable                        | Effect                                                                                                                                                                                                             |
| ------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `COMPRESS_PDF_PASSWORD`         | PDF password when `--pdfPassword` is omitted from the command. The flag is stored in shell history, so prefer this variable. If both are set, the flag wins.                                                       |
| `COMPRESS_PDF_NATIVE_MEMORY_MB` | Memory shared by the compressions running at once, counted as 3 times the size of each input. The others wait. It is not a limit for the process: open images and PDFs that wait are not counted. Default: `1024`. |
| `COMPRESS_PDF_NATIVE_PATH`      | Path to a `.node` file to use instead of the one in the package.                                                                                                                                                   |

## Moving from Ghostscript

Up to version 0.7.0 this package used Ghostscript. If you need it, install that version, which has the tag `legacy`:

```sh
npm install compress-pdf@legacy
```

What changed:

- `gsModule` and `getBinPath` are gone, and so are `COMPRESS_PDF_BIN_PATH` and `COMPRESS_PDF_SKIP_DOWNLOAD`. Remove them. Nothing is downloaded during install.
- `pdfa` is gone. Passing it is an error, because the result would not be PDF/A.
- `compatibilityLevel` starts at `1.4`, and the version of the input is kept by default. It was `1.4` by default.
- Fonts that are not in the PDF are not added to it.
- Text and drawings are not rewritten, so a PDF with few images can come out larger than with Ghostscript.
- Error messages are different.

Scripts are in the [examples folder](https://github.com/victorsoares96/compress-pdf/tree/master/examples).

## License

This project is under the MIT license. See [LICENSE](https://github.com/victorsoares96/compress-pdf/blob/master/LICENSE).
