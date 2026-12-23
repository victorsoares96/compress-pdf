//! 1-bit images: scanned text, fax pages, stencil masks.
//!
//! They get a path of their own because the 8-bit one would turn them into
//! gray. Decode (CCITT, JBIG2, Flate, raw), downsample when over-resolved for
//! the page, and write lossless JBIG2.

use hayro_ccitt::EncodingMode;
use lopdf::{Dictionary, Document, Object, ObjectId, Stream};
use rayon::prelude::*;

use crate::{
    engine::{
        color_space_channels, deref, downsample_size, filters, int, is_image, Budget, Encoded, Placements,
        MAX_IMAGE_BYTES, MIN_PIXELS,
    },
    jbig2,
};

/// With no gray levels, text needs about twice the resolution of a gray image
/// to stay readable: the target is this many times `dpi`, never under the floor.
const DPI_FACTOR: f32 = 2.0;
const MIN_DPI: f32 = 150.0;
/// Shrink from this much over the target. Lower than for photos, so the most
/// common scan (300 dpi) is reduced at the default settings.
const DOWNSAMPLE_THRESHOLD: f32 = 1.2;
/// An output pixel gets ink when this share of its area has ink. Under one half
/// so that thin strokes survive.
const INK_COVERAGE: f32 = 0.4;

/// Packed 1-bit samples as the PDF filter would output them: rows start at a
/// byte, first pixel in the highest bit.
pub struct Bitmap {
    pub width: u32,
    pub height: u32,
    bits: Vec<u8>,
}

fn stride(width: u32) -> usize {
    (width as usize).div_ceil(8)
}

impl Bitmap {
    pub fn new(width: u32, height: u32, mut bits: Vec<u8>) -> Option<Self> {
        let len = stride(width) * height as usize;
        (bits.len() >= len).then(|| {
            bits.truncate(len);
            Self { width, height, bits }
        })
    }

    pub fn row(&self, y: usize) -> &[u8] {
        let stride = stride(self.width);
        &self.bits[y * stride..(y + 1) * stride]
    }

    /// One sample (0 or 1) per byte.
    pub fn unpack_row(&self, y: usize, out: &mut [u8]) {
        for (chunk, byte) in out.chunks_mut(8).zip(self.row(y)) {
            chunk.iter_mut().enumerate().for_each(|(i, sample)| *sample = byte >> (7 - i) & 1);
        }
    }
}

fn pack(samples: impl Iterator<Item = bool>, out: &mut [u8]) {
    samples.enumerate().filter(|(_, one)| *one).for_each(|(x, _)| out[x / 8] |= 0x80 >> (x % 8));
}

struct Job<'a> {
    id: ObjectId,
    width: u32,
    height: u32,
    stream: &'a Stream,
}

/// Images with one bit per pixel, whatever filter they use.
pub fn is_bilevel(doc: &Document, dict: &Dictionary) -> bool {
    matches!(dict.get(b"ImageMask").map(|o| deref(doc, o)), Ok(Object::Boolean(true)))
        || int(doc, dict, b"BitsPerComponent") == Some(1)
        || filters(doc, dict).last().is_some_and(|f| f == b"CCITTFaxDecode" || f == b"JBIG2Decode")
}

fn collect_jobs(doc: &Document) -> Vec<Job<'_>> {
    let job = |(&id, obj): (&ObjectId, &'_ _)| {
        let Object::Stream(stream) = obj else { return None };
        let dict = &stream.dict;
        let mask = dict.has(b"ImageMask");
        if !is_image(doc, stream) || !is_bilevel(doc, dict) || !(mask || color_space_channels(doc, dict) == Some(1)) {
            return None;
        }
        // Compares exact sample values.
        if matches!(dict.get(b"Mask").map(|o| deref(doc, o)), Ok(Object::Array(_))) {
            return None;
        }
        let width = u32::try_from(int(doc, dict, b"Width")?).ok()?;
        let height = u32::try_from(int(doc, dict, b"Height")?).ok()?;
        let pixels = u64::from(width) * u64::from(height);
        (width > 0 && (MIN_PIXELS..=MAX_IMAGE_BYTES).contains(&pixels)).then_some((id, width, height))
    };
    doc.objects
        .iter()
        .filter_map(|entry| {
            let (id, width, height) = job(entry)?;
            Some(Job { id, width, height, stream: entry.1.as_stream().ok()? })
        })
        .collect()
}

// ---------------------------------------------------------------- decode

fn decode_parms<'a>(doc: &'a Document, dict: &'a Dictionary) -> Option<&'a Dictionary> {
    match deref(doc, dict.get(b"DecodeParms").ok()?) {
        Object::Array(items) => deref(doc, items.first()?).as_dict().ok(),
        other => other.as_dict().ok(),
    }
}

struct CcittRows {
    width: u32,
    rows: u32,
    max_rows: u32,
    /// Sample of a black pixel.
    black: bool,
    bits: Vec<u8>,
}

impl hayro_ccitt::Decoder for CcittRows {
    fn push_row(&mut self, changes: &[u32]) {
        if self.rows == self.max_rows {
            return;
        }
        self.rows += 1;
        let start = self.bits.len();
        self.bits.resize(start + stride(self.width), 0);
        let mut changes = changes.iter().copied().peekable();
        let mut is_black = false;
        let samples = (0..self.width).map(|x| {
            while changes.next_if(|at| *at <= x).is_some() {
                is_black = !is_black;
            }
            is_black == self.black
        });
        pack(samples, &mut self.bits[start..]);
    }
}

fn decode_ccitt(doc: &Document, job: &Job) -> Option<Bitmap> {
    let parms = decode_parms(doc, &job.stream.dict);
    let number = |key: &[u8], default| parms.and_then(|p| int(doc, p, key)).unwrap_or(default);
    let flag = |key: &[u8], default| {
        parms.and_then(|p| p.get(key).ok()).and_then(|o| deref(doc, o).as_bool().ok()).unwrap_or(default)
    };
    if number(b"Columns", 1728) != i64::from(job.width) {
        return None;
    }
    let settings = hayro_ccitt::DecodeSettings {
        columns: job.width,
        rows: job.height,
        end_of_block: flag(b"EndOfBlock", true),
        end_of_line: flag(b"EndOfLine", false),
        rows_are_byte_aligned: flag(b"EncodedByteAlign", false),
        encoding: match number(b"K", 0) {
            0 => EncodingMode::Group3_1D,
            k if k < 0 => EncodingMode::Group4,
            _ => EncodingMode::Group3_2D,
        },
        // A damaged scan stays as it is: readers may repair it differently.
        strict: true,
        cancel: None,
    };
    let mut rows = CcittRows {
        width: job.width,
        rows: 0,
        max_rows: job.height,
        black: flag(b"BlackIs1", false),
        bits: Vec::with_capacity(stride(job.width) * job.height as usize),
    };
    hayro_ccitt::decode(&job.stream.content, &mut rows, &settings).ok()?;
    Bitmap::new(job.width, job.height, rows.bits)
}

fn decode_jbig2(doc: &Document, job: &Job) -> Option<Bitmap> {
    let settings = hayro_jbig2::DecodeSettings { strict: true, ..Default::default() };
    let globals = match decode_parms(doc, &job.stream.dict).and_then(|p| p.get(b"JBIG2Globals").ok()) {
        Some(stream) => {
            let stream = deref(doc, stream).as_stream().ok()?;
            let data = if stream.dict.has(b"Filter") {
                stream.decompressed_content_with_limit(MAX_IMAGE_BYTES as usize).ok()?
            } else {
                stream.content.clone()
            };
            Some(hayro_jbig2::Globals::new(&data, &settings).ok()?)
        }
        None => None,
    };
    let page = hayro_jbig2::Page::new_embedded(&job.stream.content, globals.as_ref(), &settings).ok()?;
    if (page.width(), page.height()) != (job.width, job.height) {
        return None;
    }
    let decoded = page.decode().ok()?;
    let len = stride(job.width);
    // JBIG2 black is 1, the PDF sample of black is 0.
    let bits = decoded.rows().flat_map(|row| row.iter().flat_map(|word| (!word).to_be_bytes()).take(len)).collect();
    Bitmap::new(job.width, job.height, bits)
}

fn decode(doc: &Document, job: &Job) -> Option<Bitmap> {
    match filters(doc, &job.stream.dict).iter().map(Vec::as_slice).collect::<Vec<_>>().as_slice() {
        [b"CCITTFaxDecode"] => decode_ccitt(doc, job),
        [b"JBIG2Decode"] => decode_jbig2(doc, job),
        [] => Bitmap::new(job.width, job.height, job.stream.content.clone()),
        [b"FlateDecode"] => {
            // One extra byte per row for PNG predictors, and some slack.
            let limit = (stride(job.width) + 1) * job.height as usize + 1024;
            Bitmap::new(job.width, job.height, job.stream.decompressed_content_with_limit(limit).ok()?)
        }
        _ => None,
    }
}

// ---------------------------------------------------------------- downsample

/// (black-on-white or white-on-black, is it a halftone).
fn survey(image: &Bitmap) -> (u8, bool) {
    let (mut ones, mut changes) = (0u64, 0u64);
    let mut row = vec![0u8; image.width as usize];
    for y in 0..image.height as usize {
        image.unpack_row(y, &mut row);
        ones += row.iter().map(|s| u64::from(*s)).sum::<u64>();
        changes += row.windows(2).map(|w| u64::from(w[0] ^ w[1])).sum::<u64>();
    }
    let pixels = u64::from(image.width) * u64::from(image.height);
    // The ink is whatever there is less of.
    (u8::from(ones * 2 < pixels), changes * 8 > pixels)
}

/// Source pixels under each output pixel, with the share of each one used.
fn spans(from: u32, to: u32) -> Vec<(usize, Vec<f32>)> {
    let scale = f64::from(from) / f64::from(to);
    (0..to)
        .map(|i| {
            let (start, end) = (f64::from(i) * scale, (f64::from(i + 1) * scale).min(f64::from(from)));
            let first = start.floor();
            let count = (end.ceil() - first).max(1.0) as usize;
            let share = |k: usize| ((first + k as f64 + 1.0).min(end) - (first + k as f64).max(start)).max(0.0);
            (first as usize, (0..count).map(|k| share(k) as f32).collect())
        })
        .collect()
}

pub fn downsample(image: &Bitmap, width: u32, height: u32, ink: u8) -> Bitmap {
    let columns = spans(image.width, width);
    let area = f64::from(image.width) / f64::from(width) * f64::from(image.height) / f64::from(height);
    let needed = area as f32 * INK_COVERAGE;
    let mut source = vec![0u8; image.width as usize];
    let mut sums = vec![0f32; image.width as usize];
    let mut bits = vec![0u8; stride(width) * height as usize];
    for ((top, shares), out) in spans(image.height, height).iter().zip(bits.chunks_exact_mut(stride(width))) {
        sums.fill(0.0);
        for (k, share) in shares.iter().enumerate().filter(|(k, _)| top + k < image.height as usize) {
            image.unpack_row(top + k, &mut source);
            sums.iter_mut().zip(&source).for_each(|(sum, s)| *sum += share * f32::from(u8::from(*s == ink)));
        }
        let samples = columns.iter().map(|(left, shares)| {
            let covered: f32 = sums[*left..].iter().zip(shares).map(|(sum, share)| sum * share).sum();
            (covered >= needed) == (ink == 1)
        });
        pack(samples, out);
    }
    Bitmap { width, height, bits }
}

// ---------------------------------------------------------------- entry point

fn encode(doc: &Document, job: &Job, placed: Option<(f32, f32)>, dpi: Option<f32>, budget: &Budget) -> Option<Encoded> {
    // One byte per pixel is never held, only packed rows, but encoding is slow:
    // counting pixels keeps a page of scans from crowding out everything else.
    let _lease = budget.lease(u64::from(job.width) * u64::from(job.height) / 4);
    let mut image = decode(doc, job)?;
    let target = dpi.map(|dpi| (dpi * DPI_FACTOR).max(MIN_DPI));
    if let Some((w, h)) = target.and_then(|d| downsample_size(job.width, job.height, placed, d, DOWNSAMPLE_THRESHOLD)) {
        let (ink, halftone) = survey(&image);
        // Halftone dots are finer than the target: shrinking them makes blotches.
        if !halftone {
            image = downsample(&image, w, h, ink);
        }
    }
    let bytes = jbig2::encode(&image);
    (bytes.len() < job.stream.content.len()).then_some(Encoded {
        id: job.id,
        width: image.width,
        height: image.height,
        bytes,
        filter: b"JBIG2Decode",
        color_space: None,
    })
}

/// Smaller versions of the 1-bit images. `dpi` `None` keeps their resolution.
pub(crate) fn recompress(doc: &Document, placements: &Placements, dpi: Option<f32>, budget: &Budget) -> Vec<Encoded> {
    let jobs = collect_jobs(doc);
    jobs.par_iter().filter_map(|job| encode(doc, job, placements.get(&job.id).copied(), dpi, budget)).collect()
}

