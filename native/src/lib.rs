//! Node binding (napi-rs) for the native compression engine.
//!
//! `compress(inputs, options?)` and `analyze(input, password?)` run on a thread of
//! their own, so they never take one of libuv's few threads from file, DNS or
//! zlib work. Errors carry a stable prefix the JS layer relies on:
//! `COMPRESS_PDF_ENCRYPTED:` or `COMPRESS_PDF_NATIVE:` allow a Ghostscript
//! fallback, `COMPRESS_PDF_PAGES: <count>` says a page number is too high.

#![deny(clippy::all)]

pub mod bilevel;
pub mod document;
pub mod engine;
pub mod jbig2;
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
#[derive(Default)]
pub struct NativeCompressOptions {
    /// Target image resolution at placed size. Default 150.
    pub dpi: Option<f64>,
    /// JPEG quality 1-100. Default 60 (matches gs /ebook PSNR in the bench).
    pub quality: Option<u32>,
    /// Decoded pixels held at once, in MiB. Default 256.
    pub memory_budget_mb: Option<u32>,
    /// Skip image work: dedupe + deflate + object streams only.
    pub lossless: Option<bool>,
    /// Recompress images but never shrink them.
    pub keep_resolution: Option<bool>,
    pub password: Option<String>,
    /// Protect the output with `password`.
    pub keep_password: Option<bool>,
    /// PDF version of the output, such as 1.4.
    pub compatibility_level: Option<f64>,
    /// 1-based, in output order.
    pub pages: Option<Vec<u32>>,
    pub strip_metadata: Option<bool>,
    pub sanitize: Option<bool>,
    pub title: Option<String>,
    pub author: Option<String>,
    pub subject: Option<String>,
    pub keywords: Option<String>,
    /// Refuse a document with fonts that are not in the file.
    pub embedded_fonts_only: Option<bool>,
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

#[napi(object)]
pub struct NativeAnalysis {
    pub pages: u32,
    pub images: u32,
    pub fonts: u32,
    pub max_image_dpi: Option<f64>,
}

/// A panic must reject the promise, not abort the Node process.
fn guarded<T>(work: impl FnOnce() -> std::result::Result<T, engine::Error>) -> std::result::Result<T, engine::Error> {
    catch_unwind(AssertUnwindSafe(work))
        .unwrap_or_else(|_| Err(engine::Error::Pdf("the engine panicked".into())))
}

fn to_js_error(error: engine::Error) -> Error {
    let prefix = match error {
        engine::Error::Encrypted => "COMPRESS_PDF_ENCRYPTED",
        engine::Error::Pages(_) => "COMPRESS_PDF_PAGES",
        engine::Error::Pdf(_) => "COMPRESS_PDF_NATIVE",
    };
    Error::new(Status::GenericFailure, format!("{prefix}: {error}"))
}

/// Run `work` on a new thread and settle a promise with its result. `held`
/// goes back to the JavaScript thread to be released there.
fn in_thread<'env, T, H>(
    env: &'env Env,
    held: H,
    work: impl FnOnce(&H) -> std::result::Result<T, engine::Error> + Send + 'static,
) -> Result<Object<'env>>
where
    T: ToNapiValue + Send + 'static,
    H: Send + 'static,
{
    let (deferred, promise) = env.create_deferred::<T, Box<dyn FnOnce(Env) -> Result<T>>>()?;
    std::thread::Builder::new()
        .name("compress-pdf".into())
        .stack_size(THREAD_STACK_BYTES)
        .spawn(move || {
            let outcome = guarded(|| work(&held)).map_err(to_js_error);
            deferred.resolve(Box::new(move |_| {
                drop(held);
                outcome
            }));
        })
        .map_err(|error| Error::new(Status::GenericFailure, format!("COMPRESS_PDF_NATIVE: {error}")))?;
    Ok(promise)
}

fn engine_options(options: Option<NativeCompressOptions>) -> Result<engine::Options> {
    let options = options.unwrap_or_default();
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
        dpi: (!options.keep_resolution.unwrap_or(false)).then_some(dpi as f32),
        quality: quality as u8,
        mem_budget: u64::from(budget_mb) * 1024 * 1024,
        images: !options.lossless.unwrap_or(false),
        password: options.password,
        keep_password: options.keep_password.unwrap_or(false),
        version: options.compatibility_level.map(|v| v as f32),
        pages: options.pages,
        metadata: document::Metadata {
            title: options.title,
            author: options.author,
            subject: options.subject,
            keywords: options.keywords,
            strip: options.strip_metadata.unwrap_or(false),
            sanitize: options.sanitize.unwrap_or(false),
        },
        embedded_fonts_only: options.embedded_fonts_only.unwrap_or(false),
    })
}

/// Compress PDFs held in memory, joined in order when there are several.
/// A running compression cannot be interrupted.
#[napi(ts_return_type = "Promise<NativeCompressResult>")]
pub fn compress<'env>(
    env: &'env Env,
    inputs: Vec<Buffer>,
    options: Option<NativeCompressOptions>,
) -> Result<Object<'env>> {
    let options = engine_options(options)?;
    in_thread(env, inputs, move |inputs| {
        let inputs: Vec<&[u8]> = inputs.iter().map(AsRef::as_ref).collect();
        let (data, stats) = engine::compress(&inputs, &options)?;
        Ok(NativeCompressResult {
            data: data.into(),
            stats: NativeCompressStats {
                byte_deduped: stats.byte_deduped as u32,
                pixel_deduped: stats.pixel_deduped as u32,
                images_total: stats.images_total,
                recompressed: stats.recompressed as u32,
            },
        })
    })
}

/// Count pages, images and fonts, and measure the sharpest image.
#[napi(ts_return_type = "Promise<NativeAnalysis>")]
pub fn analyze<'env>(env: &'env Env, input: Buffer, password: Option<String>) -> Result<Object<'env>> {
    in_thread(env, input, move |input| {
        let found = engine::analyze(input, password.as_deref())?;
        Ok(NativeAnalysis {
            pages: found.pages as u32,
            images: found.images as u32,
            fonts: found.fonts as u32,
            max_image_dpi: found.max_image_dpi.map(f64::from),
        })
    })
}
