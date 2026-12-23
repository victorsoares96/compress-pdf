//! Node binding (napi-rs) for the native compression engine.
//!
//! `compress(input, options?)` runs on a thread of its own, so it never takes
//! one of libuv's few threads from file, DNS or zlib work, and resolves with
//! the new PDF bytes plus stats. Errors carry a stable prefix
//! the JS layer uses to decide on a Ghostscript fallback:
//! `COMPRESS_PDF_ENCRYPTED:` or `COMPRESS_PDF_NATIVE:`.

#![deny(clippy::all)]

pub mod engine;
#[cfg(test)]
mod tests;

use std::panic::{catch_unwind, AssertUnwindSafe};

use napi::bindgen_prelude::*;
use napi_derive::napi;

const DEFAULT_DPI: f64 = 150.0;
const DEFAULT_QUALITY: u32 = 60;
const DEFAULT_MEMORY_BUDGET_MB: u32 = 256;
const THREAD_STACK_BYTES: usize = 8 * 1024 * 1024;

#[napi(object)]
pub struct NativeCompressOptions {
    /// Target image resolution at placed size. Default 150.
    pub dpi: Option<f64>,
    /// JPEG quality 1-100. Default 60 (matches gs /ebook PSNR in the bench).
    pub quality: Option<u32>,
    /// Decoded pixels held at once, in MiB. Default 256.
    pub memory_budget_mb: Option<u32>,
    /// Skip image work: dedupe + deflate + object streams only.
    pub lossless: Option<bool>,
}

#[napi(object)]
pub struct NativeCompressStats {
    pub byte_deduped: u32,
    pub pixel_deduped: u32,
    pub images_total: u32,
    pub recompressed: u32,
}

#[napi(object)]
pub struct NativeCompressResult {
    pub data: Buffer,
    pub stats: NativeCompressStats,
}

type Outcome = Result<NativeCompressResult>;

/// A panic must reject the promise, not abort the Node process.
fn guarded<T>(work: impl FnOnce() -> std::result::Result<T, engine::Error>) -> std::result::Result<T, engine::Error> {
    catch_unwind(AssertUnwindSafe(work))
        .unwrap_or_else(|_| Err(engine::Error::Pdf("the engine panicked".into())))
}

fn run(input: &[u8], options: &engine::Options) -> Outcome {
    match guarded(|| engine::compress(input, options)) {
        Ok((data, stats)) => Ok(NativeCompressResult {
            data: data.into(),
            stats: NativeCompressStats {
                byte_deduped: stats.byte_deduped as u32,
                pixel_deduped: stats.pixel_deduped as u32,
                images_total: stats.images_total,
                recompressed: stats.recompressed as u32,
            },
        }),
        Err(error) => {
            let prefix = match error {
                engine::Error::Encrypted => "COMPRESS_PDF_ENCRYPTED",
                engine::Error::Pdf(_) => "COMPRESS_PDF_NATIVE",
            };
            Err(Error::new(Status::GenericFailure, format!("{prefix}: {error}")))
        }
    }
}

fn engine_options(options: Option<NativeCompressOptions>) -> Result<engine::Options> {
    let options = options.unwrap_or(NativeCompressOptions {
        dpi: None,
        quality: None,
        memory_budget_mb: None,
        lossless: None,
    });
    let dpi = options.dpi.unwrap_or(DEFAULT_DPI);
    if !(1.0..=600.0).contains(&dpi) {
        return Err(Error::new(Status::InvalidArg, format!("dpi must be between 1 and 600, got {dpi}")));
    }
    let quality = options.quality.unwrap_or(DEFAULT_QUALITY);
    if !(1..=100).contains(&quality) {
        return Err(Error::new(
            Status::InvalidArg,
            format!("quality must be between 1 and 100, got {quality}"),
        ));
    }
    let budget_mb = options.memory_budget_mb.unwrap_or(DEFAULT_MEMORY_BUDGET_MB).max(1);
    Ok(engine::Options {
        dpi: dpi as f32,
        quality: quality as u8,
        mem_budget: u64::from(budget_mb) * 1024 * 1024,
        images: !options.lossless.unwrap_or(false),
    })
}

/// Compress a PDF held in memory. A running compression cannot be interrupted.
#[napi(ts_return_type = "Promise<NativeCompressResult>")]
pub fn compress<'env>(
    env: &'env Env,
    input: Buffer,
    options: Option<NativeCompressOptions>,
) -> Result<Object<'env>> {
    let options = engine_options(options)?;
    let (deferred, promise) = env.create_deferred::<NativeCompressResult, Box<dyn FnOnce(Env) -> Outcome>>()?;
    std::thread::Builder::new()
        .name("compress-pdf".into())
        .stack_size(THREAD_STACK_BYTES)
        .spawn(move || {
            let outcome = run(&input, &options);
            // `input` goes back to the JavaScript thread to be released there.
            deferred.resolve(Box::new(move |_| {
                drop(input);
                outcome
            }));
        })
        .map_err(|error| Error::new(Status::GenericFailure, format!("COMPRESS_PDF_NATIVE: {error}")))?;
    Ok(promise)
}
