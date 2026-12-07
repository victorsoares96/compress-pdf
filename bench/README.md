# Benchmark: lopdf (Rust) vs Ghostscript

Throwaway benchmark to decide whether a native Rust engine is worth adding
next to Ghostscript. Not part of the published package.

## Setup

```sh
# Rust (once)
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal
source ~/.cargo/env

# Build the Rust engine
cd bench/lopdf-compress && cargo build --release && cd ../..
```

Also needs `gs`, `pdfinfo`/`pdftoppm` (poppler-utils) and GNU `/usr/bin/time`.

## Run

```sh
python3 bench/bench.py --runs 3 examples/A17_FlightPlan.pdf path/to/other.pdf ...
```

Results: stdout + `bench/results.md`. Output PDFs and page renders:
`bench/out/<file>/`.

## Engines

| Engine | What |
|---|---|
| `gs /ebook` | `-dPDFSETTINGS=/ebook` (150 dpi images) |
| `gs /screen` | `-dPDFSETTINGS=/screen` (72 dpi images) |
| `lopdf 150dpi q60` | byte + pixel dedupe, downsample to 150 dpi at placed size (CTM), JPEG q60, Flate 9, object streams |
| `lopdf 72dpi q50` | same, 72 dpi, JPEG q50 |
| `lopdf lossless` | byte dedupe + Flate 9 + object streams only |

q60 was calibrated to match `gs /ebook` PSNR on the image-heavy sample
(34.2 dB both). The Rust engine only handles 8-bit Gray/RGB images in
DCT/Flate; see the doc comment in `lopdf-compress/src/main.rs` for what it
skips on purpose. `--mem-mb` (default 256) caps decoded pixels held at once.

### Memory experiments (flags kept for reproduction)

| Flag / env | What | Result (peak RSS) |
|---|---|---|
| `--mmap` | map the input instead of reading it into a Vec | ≈0 to −5% |
| `--features mimalloc` (build) | mimalloc global allocator | **+43–103%**, rejected |
| `MALLOC_ARENA_MAX=2` | fewer glibc arenas | no effect |
| `MALLOC_MMAP_THRESHOLD_=1048576` | stop glibc's dynamic mmap threshold from parking big freed buffers in the heap | −15% image-heavy, −30% CAD, 0 elsewhere |
| `--two-pass` | `load_filtered` twice: hash pixels and drop image bytes during load, then re-encode during load | −20% on Chrome/Typst (many duplicated images), **+9–29%** on Livro/CAD/A17. Not reentrant: lopdf's filter is a plain `fn`, so the plan lives in process-global state and two documents cannot be processed at once in one process. Rejected for a library unless lopdf accepts a closure filter |

Ghostscript results are cached in `out/<file>/gs-*.json` (they do not change
between prototype iterations); pass `--no-cache` to re-run them.

## Metrics

- **size / redução**: output size vs original.
- **wall / cpu**: median of `--runs`. lopdf uses all cores (rayon); gs is single-threaded, so compare `cpu` too.
- **RSS**: peak memory.
- **páginas**: page count matches the original (`pdfinfo`).
- **PSNR min**: worst PSNR of pages 1 and middle, rendered by `pdftoppm` at 72 dpi vs the original. ≥ 35 dB is visually near-identical; < 25 dB means visible loss or a rendering difference worth opening the PNG for.
