//! Node binding (napi-rs) for the native compression engine.
//!
//! `compress(input, options?, signal?)` runs on libuv's thread pool and
//! resolves with the new PDF bytes plus stats. Errors carry a stable prefix
//! the JS layer uses to decide on a Ghostscript fallback:
//! `COMPRESS_PDF_ENCRYPTED:` or `COMPRESS_PDF_NATIVE:`.

#![deny(clippy::all)]

pub mod engine;

use napi::bindgen_prelude::*;
use napi_derive::napi;

const DEFAULT_DPI: f64 = 150.0;
const DEFAULT_QUALITY: u32 = 60;
const DEFAULT_MEMORY_BUDGET_MB: u32 = 256;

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

pub struct CompressTask {
    input: Buffer,
    options: engine::Options,
}

impl Task for CompressTask {
    type Output = (Vec<u8>, engine::Stats);
    type JsValue = NativeCompressResult;

    fn compute(&mut self) -> Result<Self::Output> {
        engine::compress(&self.input, &self.options).map_err(|error| {
            let prefix = match error {
                engine::Error::Encrypted => "COMPRESS_PDF_ENCRYPTED",
                engine::Error::Pdf(_) => "COMPRESS_PDF_NATIVE",
            };
            Error::new(Status::GenericFailure, format!("{prefix}: {error}"))
        })
    }

    fn resolve(&mut self, _env: Env, (data, stats): Self::Output) -> Result<Self::JsValue> {
        Ok(NativeCompressResult {
            data: data.into(),
            stats: NativeCompressStats {
                byte_deduped: stats.byte_deduped as u32,
                pixel_deduped: stats.pixel_deduped as u32,
                images_total: stats.images_total,
                recompressed: stats.recompressed as u32,
            },
        })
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

/// Compress a PDF held in memory. An aborted `signal` rejects the task if it
/// has not started yet; a running task finishes (it cannot be interrupted).
#[napi]
pub fn compress(
    input: Buffer,
    options: Option<NativeCompressOptions>,
    signal: Option<AbortSignal>,
) -> Result<AsyncTask<CompressTask>> {
    let options = engine_options(options)?;
    Ok(AsyncTask::with_optional_signal(CompressTask { input, options }, signal))
}
