//! Benchmark-only PDF compressor: lopdf + image (decode) + fast_image_resize
//! + jpeg-encoder + flate2.
//!
//! Pipeline (mirrors the bulk of what `gs -dPDFSETTINGS=/ebook` gains):
//!   1. Byte dedupe: image streams with identical dict + bytes collapse.
//!   2. Placement scan: walk page/form content streams tracking the CTM to
//!      learn the largest size each image is drawn at (like gs).
//!   3. Pixel dedupe: decode every candidate, hash its pixels; images with the
//!      same pixels (Skia re-encodes the same picture per use) collapse to one
//!      object, downsampled for the largest placement of the group.
//!   4. Downsample to `--dpi` when the image exceeds 1.5x the target (gs
//!      DownsampleThreshold), Catmull-Rom. Images never drawn from a content
//!      stream fall back to A4 page size.
//!   5. Re-encode as JPEG (`--quality`, optimized Huffman, 4:2:0, optional
//!      progressive); keep the result only if smaller.
//!   6. Re-deflate every other stream at level 9; prune unused objects.
//!
//! Decoding is capped by `--mem-mb`: workers wait for budget before holding
//! a decoded image, so peak RSS tracks the cap, not image count x threads.
//!
//! Skipped on purpose (gs handles them, this does not): CMYK/Indexed/Lab,
//! JBIG2/CCITT/JPX, image masks, /Decode arrays, non-8-bit images and
//! encrypted files (exit code 3).
//!
//! Usage: lopdf-compress <in.pdf> <out.pdf> [--dpi 150] [--quality 60]
//!        [--progressive] [--mem-mb 256] [--no-images]

use std::{
    collections::{hash_map::DefaultHasher, BTreeMap, HashMap},
    env,
    hash::{Hash, Hasher},
    io::Write,
    process,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Condvar, Mutex, OnceLock,
    },
    time::Instant,
};

use anyhow::{bail, Context, Result};
use fast_image_resize as fr;
use flate2::{write::ZlibEncoder, Compression};
use image::ImageFormat;
use jpeg_encoder::{ColorType, Encoder, SamplingFactor};
use lopdf::{Dictionary, Document, LoadOptions, Object, ObjectId, SaveOptions, Stream};
use rayon::prelude::*;

#[cfg(feature = "mimalloc")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

const A4_LONG_SIDE_IN: f32 = 11.69;
const MIN_PIXELS: u64 = 64 * 64;
const DOWNSAMPLE_THRESHOLD: f32 = 1.5;
const MAX_FORM_DEPTH: u8 = 8;

type Matrix = [f32; 6];
const IDENTITY: Matrix = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];

struct Opts {
    input: String,
    output: String,
    dpi: f32,
    max_px: u32,
    quality: u8,
    progressive: bool,
    mmap: bool,
    two_pass: bool,
    mem_budget: u64,
    images: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum ColorSpace {
    Gray,
    Rgb,
}

impl ColorSpace {
    fn channels(self) -> u64 {
        match self {
            ColorSpace::Gray => 1,
            ColorSpace::Rgb => 3,
        }
    }
}

enum Source {
    Jpeg,
    Raw,
}

struct Job<'a> {
    id: ObjectId,
    width: u32,
    height: u32,
    color: ColorSpace,
    source: Source,
    stream: &'a Stream,
    /// Dict entries that change how the pixels are shown (ColorSpace, SMask,
    /// Interpolate...). Two images dedupe only if these match too.
    semantics: String,
}

impl Job<'_> {
    /// Rough peak bytes while this image is being processed.
    fn cost(&self) -> u64 {
        let decoded = self.width as u64 * self.height as u64 * self.color.channels();
        decoded + decoded / 4
    }
}

struct Encoded {
    id: ObjectId,
    width: u32,
    height: u32,
    bytes: Vec<u8>,
}

/// Counting semaphore over bytes of decoded pixels held at once.
struct Budget {
    used: Mutex<u64>,
    freed: Condvar,
    cap: u64,
}

struct Lease<'a> {
    budget: &'a Budget,
    bytes: u64,
}

impl Budget {
    fn new(cap: u64) -> Self {
        Self { used: Mutex::new(0), freed: Condvar::new(), cap }
    }

    /// Blocks until `bytes` fit. An image larger than the whole cap runs alone.
    fn lease(&self, bytes: u64) -> Lease<'_> {
        let bytes = bytes.min(self.cap);
        let mut used = self.used.lock().unwrap();
        while *used + bytes > self.cap {
            used = self.freed.wait(used).unwrap();
        }
        *used += bytes;
        Lease { budget: self, bytes }
    }
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        *self.budget.used.lock().unwrap() -= self.bytes;
        self.budget.freed.notify_all();
    }
}

#[derive(Default)]
struct Stats {
    byte_deduped: usize,
    pixel_deduped: usize,
    images_total: u32,
    recompressed: usize,
    flate_saved: i64,
    skipped: BTreeMap<&'static str, u32>,
}

fn parse_args() -> Result<Opts> {
    let mut args = env::args().skip(1);
    let input = args.next().context("missing <in.pdf>")?;
    let output = args.next().context("missing <out.pdf>")?;
    let mut dpi: f32 = 150.0;
    let mut quality: u8 = 60;
    let mut progressive = false;
    let mut mmap = false;
    let mut two_pass = false;
    let mut mem_mb: u64 = 256;
    let mut images = true;
    while let Some(flag) = args.next() {
        match flag.as_str() {
            "--dpi" => dpi = args.next().context("--dpi needs a value")?.parse()?,
            "--quality" => quality = args.next().context("--quality needs a value")?.parse()?,
            "--progressive" => progressive = true,
            "--mmap" => mmap = true,
            "--two-pass" => two_pass = true,
            "--mem-mb" => mem_mb = args.next().context("--mem-mb needs a value")?.parse()?,
            "--no-images" => images = false,
            other => bail!("unknown flag {other}"),
        }
    }
    Ok(Opts {
        input,
        output,
        dpi,
        max_px: (dpi * A4_LONG_SIDE_IN).round() as u32,
        quality,
        progressive,
        mmap,
        two_pass,
        mem_budget: mem_mb * 1024 * 1024,
        images,
    })
}

// ---------------------------------------------------------------- helpers

fn deref<'a>(doc: &'a Document, obj: &'a Object) -> &'a Object {
    match obj {
        Object::Reference(id) => doc.get_object(*id).unwrap_or(obj),
        _ => obj,
    }
}

fn name<'a>(doc: &'a Document, dict: &'a Dictionary, key: &[u8]) -> Option<&'a [u8]> {
    deref(doc, dict.get(key).ok()?).as_name().ok()
}

fn int(doc: &Document, dict: &Dictionary, key: &[u8]) -> Option<i64> {
    deref(doc, dict.get(key).ok()?).as_i64().ok()
}

fn is_image(doc: &Document, stream: &Stream) -> bool {
    name(doc, &stream.dict, b"Subtype") == Some(b"Image")
}

fn rewrite_refs(obj: &mut Object, remap: &HashMap<ObjectId, ObjectId>) {
    match obj {
        Object::Reference(id) => {
            if let Some(canonical) = remap.get(id) {
                *id = *canonical;
            }
        }
        Object::Array(items) => items.iter_mut().for_each(|o| rewrite_refs(o, remap)),
        Object::Dictionary(dict) => dict.iter_mut().for_each(|(_, o)| rewrite_refs(o, remap)),
        Object::Stream(stream) => stream.dict.iter_mut().for_each(|(_, o)| rewrite_refs(o, remap)),
        _ => {}
    }
}

/// Point every reference to a key of `remap` at its value and drop the keys.
fn merge_objects(doc: &mut Document, remap: &HashMap<ObjectId, ObjectId>) {
    if remap.is_empty() {
        return;
    }
    doc.objects.values_mut().for_each(|o| rewrite_refs(o, remap));
    doc.trailer.iter_mut().for_each(|(_, o)| rewrite_refs(o, remap));
    for id in remap.keys() {
        doc.objects.remove(id);
    }
}

// ---------------------------------------------------------------- 1. byte dedupe

/// Lossless: collapse image streams with identical dict + bytes. Repeats so
/// images whose only difference was a duplicated /SMask reference collapse.
fn dedupe_bytes(doc: &mut Document) -> usize {
    let mut total = 0;
    for _ in 0..4 {
        let mut first: HashMap<(String, &[u8]), ObjectId> = HashMap::new();
        let mut remap = HashMap::new();
        for (&id, obj) in &doc.objects {
            let Object::Stream(stream) = obj else { continue };
            if !is_image(doc, stream) {
                continue;
            }
            let key = (format!("{:?}", stream.dict), stream.content.as_slice());
            match first.get(&key) {
                Some(&canonical) => {
                    remap.insert(id, canonical);
                }
                None => {
                    first.insert(key, id);
                }
            }
        }
        if remap.is_empty() {
            break;
        }
        total += remap.len();
        merge_objects(doc, &remap);
    }
    total
}

// ---------------------------------------------------------------- 2. placements

/// `m × n` in PDF row-vector convention (what `cm` does: CTM' = M × CTM).
fn mul(m: &Matrix, n: &Matrix) -> Matrix {
    [
        m[0] * n[0] + m[1] * n[2],
        m[0] * n[1] + m[1] * n[3],
        m[2] * n[0] + m[3] * n[2],
        m[2] * n[1] + m[3] * n[3],
        m[4] * n[0] + m[5] * n[2] + n[4],
        m[4] * n[1] + m[5] * n[3] + n[5],
    ]
}

fn matrix_of(doc: &Document, obj: &Object) -> Option<Matrix> {
    let items = deref(doc, obj).as_array().ok()?;
    if items.len() != 6 {
        return None;
    }
    let mut m = [0.0; 6];
    for (slot, item) in m.iter_mut().zip(items) {
        *slot = deref(doc, item).as_float().ok()?;
    }
    Some(m)
}

fn xobject_id(doc: &Document, resources: &[&Dictionary], key: &[u8]) -> Option<ObjectId> {
    resources.iter().find_map(|res| {
        let xobjects = deref(doc, res.get(b"XObject").ok()?).as_dict().ok()?;
        xobjects.get(key).ok()?.as_reference().ok()
    })
}

type Placements = HashMap<ObjectId, (f32, f32)>;

fn is_space(b: u8) -> bool {
    matches!(b, b'\0' | b'\t' | b'\n' | b'\x0c' | b'\r' | b' ')
}

fn is_delim(b: u8) -> bool {
    matches!(b, b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%')
}

/// Minimal streaming content-stream lexer: calls `on_op(operator, numeric
/// operands, last name operand)` for every operator without building the
/// whole operation list (vector-heavy pages have millions of operators).
/// Strings, hex strings, arrays, dicts and inline images are skipped.
fn for_each_op(bytes: &[u8], mut on_op: impl FnMut(&[u8], &[f32], Option<&[u8]>)) {
    let mut nums: Vec<f32> = Vec::new();
    let mut last_name: Option<&[u8]> = None;
    let mut i = 0;
    let n = bytes.len();
    while i < n {
        let b = bytes[i];
        if is_space(b) {
            i += 1;
        } else if b == b'%' {
            while i < n && bytes[i] != b'\n' && bytes[i] != b'\r' {
                i += 1;
            }
        } else if b == b'(' {
            let mut depth = 0usize;
            while i < n {
                match bytes[i] {
                    b'\\' => i += 1,
                    b'(' => depth += 1,
                    b')' => {
                        depth -= 1;
                        if depth == 0 {
                            i += 1;
                            break;
                        }
                    }
                    _ => {}
                }
                i += 1;
            }
        } else if b == b'<' && bytes.get(i + 1) != Some(&b'<') {
            while i < n && bytes[i] != b'>' {
                i += 1;
            }
            i += 1;
        } else if b == b'/' {
            let start = i + 1;
            i += 1;
            while i < n && !is_space(bytes[i]) && !is_delim(bytes[i]) {
                i += 1;
            }
            last_name = Some(&bytes[start..i]);
        } else if is_delim(b) {
            i += if (b == b'<' || b == b'>') && bytes.get(i + 1) == Some(&b) { 2 } else { 1 };
        } else {
            let start = i;
            while i < n && !is_space(bytes[i]) && !is_delim(bytes[i]) {
                i += 1;
            }
            let token = &bytes[start..i];
            if matches!(token[0], b'0'..=b'9' | b'+' | b'-' | b'.') {
                if let Some(v) = std::str::from_utf8(token).ok().and_then(|s| s.parse().ok()) {
                    nums.push(v);
                }
                continue;
            }
            if token == b"BI" {
                // Inline image: skip to whitespace-delimited "EI" after "ID".
                while i + 2 < n && !(is_space(bytes[i]) && &bytes[i + 1..i + 3] == b"ID") {
                    i += 1;
                }
                i += 3;
                while i + 3 < n && !(is_space(bytes[i]) && &bytes[i + 1..i + 3] == b"EI" && (i + 3 == n || is_space(bytes[i + 3]))) {
                    i += 1;
                }
                i += 3;
            } else if !matches!(token, b"true" | b"false" | b"null") {
                on_op(token, &nums, last_name);
            }
            nums.clear();
            last_name = None;
        }
    }
}

/// Largest on-page size, in inches (along image x, along image y), at which
/// each image XObject is drawn.
fn scan_content(doc: &Document, bytes: &[u8], resources: &[&Dictionary], base: Matrix, depth: u8, placed: &mut Placements) {
    let mut stack = Vec::new();
    let mut ctm = base;
    for_each_op(bytes, |op, nums, last_name| {
        match op {
            b"q" => stack.push(ctm),
            b"Q" => ctm = stack.pop().unwrap_or(base),
            b"cm" if nums.len() >= 6 => {
                let m: Matrix = nums[nums.len() - 6..].try_into().unwrap();
                ctm = mul(&m, &ctm);
            }
            b"Do" => {
                let Some(key) = last_name else { return };
                let Some(id) = xobject_id(doc, resources, key) else { return };
                let Ok(stream) = doc.get_object(id).and_then(Object::as_stream) else { return };
                match name(doc, &stream.dict, b"Subtype") {
                    Some(b"Image") => {
                        let w = ctm[0].hypot(ctm[1]) / 72.0;
                        let h = ctm[2].hypot(ctm[3]) / 72.0;
                        let entry = placed.entry(id).or_insert((0.0, 0.0));
                        entry.0 = entry.0.max(w);
                        entry.1 = entry.1.max(h);
                    }
                    Some(b"Form") if depth < MAX_FORM_DEPTH => {
                        let form_matrix = stream
                            .dict
                            .get(b"Matrix")
                            .ok()
                            .and_then(|m| matrix_of(doc, m))
                            .unwrap_or(IDENTITY);
                        let own = stream.dict.get(b"Resources").ok().and_then(|r| deref(doc, r).as_dict().ok());
                        let mut form_resources: Vec<&Dictionary> = own.into_iter().collect();
                        form_resources.extend_from_slice(resources);
                        let body = if stream.dict.has(b"Filter") {
                            stream.decompressed_content().unwrap_or_default()
                        } else {
                            stream.content.clone()
                        };
                        scan_content(doc, &body, &form_resources, mul(&form_matrix, &ctm), depth + 1, placed);
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    });
}

fn merge_placements(mut a: Placements, b: Placements) -> Placements {
    for (id, (w, h)) in b {
        let entry = a.entry(id).or_insert((0.0, 0.0));
        entry.0 = entry.0.max(w);
        entry.1 = entry.1.max(h);
    }
    a
}

fn image_placements(doc: &Document) -> Placements {
    let pages: Vec<ObjectId> = doc.get_pages().into_values().collect();
    pages
        .par_iter()
        .map(|&page_id| {
            let mut placed = HashMap::new();
            let bytes = doc.get_page_content(page_id);
            let Ok((own, inherited)) = doc.get_page_resources(page_id) else { return placed };
            let mut resources: Vec<&Dictionary> = own.into_iter().collect();
            resources.extend(inherited.iter().filter_map(|id| doc.get_dictionary(*id).ok()));
            scan_content(doc, &bytes, &resources, IDENTITY, 0, &mut placed);
            placed
        })
        .reduce(HashMap::new, merge_placements)
}

// ---------------------------------------------------------------- candidates

fn color_space(doc: &Document, dict: &Dictionary) -> Option<ColorSpace> {
    match deref(doc, dict.get(b"ColorSpace").ok()?) {
        Object::Name(n) => match n.as_slice() {
            b"DeviceGray" | b"G" => Some(ColorSpace::Gray),
            b"DeviceRGB" | b"RGB" => Some(ColorSpace::Rgb),
            _ => None,
        },
        Object::Array(items) => match deref(doc, items.first()?).as_name().ok()? {
            b"CalGray" => Some(ColorSpace::Gray),
            b"CalRGB" => Some(ColorSpace::Rgb),
            b"ICCBased" => {
                let profile = deref(doc, items.get(1)?).as_stream().ok()?;
                match int(doc, &profile.dict, b"N")? {
                    1 => Some(ColorSpace::Gray),
                    3 => Some(ColorSpace::Rgb),
                    _ => None,
                }
            }
            _ => None,
        },
        _ => None,
    }
}

fn filters(doc: &Document, dict: &Dictionary) -> Vec<Vec<u8>> {
    match dict.get(b"Filter").map(|o| deref(doc, o)) {
        Ok(Object::Name(n)) => vec![n.clone()],
        Ok(Object::Array(items)) => items
            .iter()
            .filter_map(|o| deref(doc, o).as_name().ok().map(<[u8]>::to_vec))
            .collect(),
        _ => Vec::new(),
    }
}

fn semantics(dict: &Dictionary) -> String {
    let mut d = dict.clone();
    for key in [&b"Filter"[..], b"DecodeParms", b"Length", b"Width", b"Height"] {
        d.remove(key);
    }
    format!("{d:?}")
}

fn collect_jobs<'a>(doc: &'a Document, stats: &mut Stats) -> Vec<Job<'a>> {
    let mut jobs = Vec::new();
    for (&id, obj) in &doc.objects {
        let Object::Stream(stream) = obj else { continue };
        if !is_image(doc, stream) {
            continue;
        }
        stats.images_total += 1;
        let dict = &stream.dict;
        let mut skip = |reason| *stats.skipped.entry(reason).or_default() += 1;

        if matches!(dict.get(b"ImageMask").map(|o| deref(doc, o)), Ok(Object::Boolean(true))) {
            skip("image mask");
            continue;
        }
        if dict.has(b"Decode") {
            skip("/Decode array");
            continue;
        }
        if int(doc, dict, b"BitsPerComponent") != Some(8) {
            skip("not 8-bit");
            continue;
        }
        let (Some(w), Some(h)) = (int(doc, dict, b"Width"), int(doc, dict, b"Height")) else {
            skip("no size");
            continue;
        };
        if w <= 0 || h <= 0 || (w as u64) * (h as u64) < MIN_PIXELS {
            skip("tiny");
            continue;
        }
        let Some(color) = color_space(doc, dict) else {
            skip("color space (CMYK/Indexed/other)");
            continue;
        };
        let f = filters(doc, dict);
        let source = match f.iter().map(Vec::as_slice).collect::<Vec<_>>().as_slice() {
            [b"DCTDecode"] => Source::Jpeg,
            [] | [b"FlateDecode"] => Source::Raw,
            _ => {
                skip("filter (JBIG2/CCITT/JPX/chain)");
                continue;
            }
        };
        jobs.push(Job {
            id,
            width: w as u32,
            height: h as u32,
            color,
            source,
            stream,
            semantics: semantics(dict),
        });
    }
    jobs
}

// ---------------------------------------------------------------- pixels

/// Decoded pixels, tightly packed in the job's color space.
fn decode(job: &Job) -> Option<Vec<u8>> {
    let pixels = match job.source {
        Source::Jpeg => {
            let img = image::load_from_memory_with_format(&job.stream.content, ImageFormat::Jpeg).ok()?;
            if img.width() != job.width || img.height() != job.height {
                return None;
            }
            match job.color {
                ColorSpace::Gray => img.into_luma8().into_raw(),
                ColorSpace::Rgb => img.into_rgb8().into_raw(),
            }
        }
        Source::Raw if job.stream.dict.has(b"Filter") => job.stream.decompressed_content().ok()?,
        Source::Raw => job.stream.content.clone(),
    };
    let expected = job.width as u64 * job.height as u64 * job.color.channels();
    (pixels.len() as u64 == expected).then_some(pixels)
}

fn pixel_key(job: &Job, budget: &Budget) -> Option<u64> {
    let _lease = budget.lease(job.cost());
    let pixels = decode(job)?;
    let mut h = DefaultHasher::new();
    (job.width, job.height, job.color, &job.semantics).hash(&mut h);
    h.write(&pixels);
    Some(h.finish())
}

/// Scale factor (< 1) to bring the image down to `dpi` at its placed size,
/// or `None` when it is not over-resolved enough to bother.
fn downsample_scale(width: u32, height: u32, placed: Option<(f32, f32)>, dpi: f32, max_px: u32) -> Option<f32> {
    match placed {
        Some((w_in, h_in)) if w_in > 0.0 && h_in > 0.0 => {
            let needed = (w_in * dpi / width as f32).max(h_in * dpi / height as f32);
            (needed * DOWNSAMPLE_THRESHOLD < 1.0).then_some(needed)
        }
        _ => {
            let long = width.max(height);
            (long > max_px).then(|| max_px as f32 / long as f32)
        }
    }
}

fn resize(pixels: Vec<u8>, w: u32, h: u32, nw: u32, nh: u32, color: ColorSpace) -> Option<Vec<u8>> {
    let pixel_type = match color {
        ColorSpace::Gray => fr::PixelType::U8,
        ColorSpace::Rgb => fr::PixelType::U8x3,
    };
    let src = fr::images::Image::from_vec_u8(w, h, pixels, pixel_type).ok()?;
    let mut dst = fr::images::Image::new(nw, nh, pixel_type);
    let options = fr::ResizeOptions::new().resize_alg(fr::ResizeAlg::Convolution(fr::FilterType::CatmullRom));
    fr::Resizer::new().resize(&src, &mut dst, &options).ok()?;
    Some(dst.into_vec())
}

/// Downsample (if over-resolved for its placement) and JPEG-encode pixels.
/// Returns (jpeg bytes, width, height).
#[allow(clippy::too_many_arguments)]
fn to_jpeg(
    mut pixels: Vec<u8>,
    mut w: u32,
    mut h: u32,
    color: ColorSpace,
    placed: Option<(f32, f32)>,
    dpi: f32,
    max_px: u32,
    quality: u8,
    progressive: bool,
) -> Option<(Vec<u8>, u32, u32)> {
    if let Some(scale) = downsample_scale(w, h, placed, dpi, max_px) {
        let nw = ((w as f32 * scale).round() as u32).max(1);
        let nh = ((h as f32 * scale).round() as u32).max(1);
        pixels = resize(pixels, w, h, nw, nh, color)?;
        (w, h) = (nw, nh);
    }
    let (w16, h16) = (u16::try_from(w).ok()?, u16::try_from(h).ok()?);
    let mut bytes = Vec::new();
    let mut encoder = Encoder::new(&mut bytes, quality);
    encoder.set_optimized_huffman_tables(true);
    encoder.set_progressive(progressive);
    let color_type = match color {
        ColorSpace::Gray => ColorType::Luma,
        ColorSpace::Rgb => {
            encoder.set_sampling_factor(SamplingFactor::R_4_2_0);
            ColorType::Rgb
        }
    };
    encoder.encode(&pixels, w16, h16, color_type).ok()?;
    Some((bytes, w, h))
}

fn encode(job: &Job, placed: Option<(f32, f32)>, opts: &Opts, budget: &Budget) -> Option<Encoded> {
    let _lease = budget.lease(job.cost());
    let pixels = decode(job)?;
    let (bytes, width, height) = to_jpeg(
        pixels,
        job.width,
        job.height,
        job.color,
        placed,
        opts.dpi,
        opts.max_px,
        opts.quality,
        opts.progressive,
    )?;
    (bytes.len() < job.stream.content.len()).then_some(Encoded { id: job.id, width, height, bytes })
}

fn set_jpeg(stream: &mut Stream, bytes: Vec<u8>, width: u32, height: u32) {
    stream.dict.set("Filter", Object::Name(b"DCTDecode".to_vec()));
    stream.dict.remove(b"DecodeParms");
    stream.dict.set("Width", Object::Integer(width.into()));
    stream.dict.set("Height", Object::Integer(height.into()));
    stream.set_content(bytes);
}

fn apply(doc: &mut Document, enc: Encoded) {
    let Ok(Object::Stream(stream)) = doc.get_object_mut(enc.id) else { return };
    set_jpeg(stream, enc.bytes, enc.width, enc.height);
}

// ---------------------------------------------------------------- two-pass (low memory)
//
// `load_filtered` hands every parsed object to a plain `fn` before it is
// stored, possibly from rayon's pool. Pass 1 hashes image pixels there and
// drops the bytes, so the document never holds original images; pass 2
// re-encodes representatives there. State is global because the filter
// cannot capture.

struct TwoPassConfig {
    dpi: f32,
    max_px: u32,
    quality: u8,
    progressive: bool,
    budget: Budget,
}

enum Action {
    Encode { placed: Option<(f32, f32)>, color: ColorSpace },
    DuplicateOf(ObjectId),
}

static TP_CONFIG: OnceLock<TwoPassConfig> = OnceLock::new();
static TP_HASHES: Mutex<Vec<(ObjectId, u64)>> = Mutex::new(Vec::new());
static TP_PLAN: OnceLock<HashMap<ObjectId, Action>> = OnceLock::new();
static TP_RECOMPRESSED: AtomicUsize = AtomicUsize::new(0);
static TP_NOT_SMALLER: AtomicUsize = AtomicUsize::new(0);

/// Candidate check on direct values only (no document to deref against).
/// Returns (width, height, is_jpeg).
fn quick_candidate(dict: &Dictionary) -> Option<(u32, u32, bool)> {
    if !matches!(dict.get(b"Subtype").and_then(Object::as_name), Ok(b"Image"))
        || matches!(dict.get(b"ImageMask"), Ok(Object::Boolean(true)))
        || dict.has(b"Decode")
        || dict.get(b"BitsPerComponent").and_then(Object::as_i64).ok() != Some(8)
    {
        return None;
    }
    let w = u32::try_from(dict.get(b"Width").and_then(Object::as_i64).ok()?).ok()?;
    let h = u32::try_from(dict.get(b"Height").and_then(Object::as_i64).ok()?).ok()?;
    if (w as u64) * (h as u64) < MIN_PIXELS {
        return None;
    }
    let filter = match dict.get(b"Filter") {
        Err(_) => None,
        Ok(Object::Name(n)) => Some(n.as_slice()),
        Ok(Object::Array(a)) if a.len() == 1 => Some(a[0].as_name().ok()?),
        _ => return None,
    };
    match filter {
        Some(b"DCTDecode") => Some((w, h, true)),
        None | Some(b"FlateDecode") => Some((w, h, false)),
        _ => None,
    }
}

/// Decode to tightly packed Gray (1) or RGB (3). `channels` None = infer.
fn decode_pixels(stream: &Stream, w: u32, h: u32, jpeg: bool, channels: Option<u64>) -> Option<(Vec<u8>, u64)> {
    let px = w as u64 * h as u64;
    if jpeg {
        let img = image::load_from_memory_with_format(&stream.content, ImageFormat::Jpeg).ok()?;
        if img.width() != w || img.height() != h {
            return None;
        }
        let ch = channels.unwrap_or(if img.color().channel_count() == 1 { 1 } else { 3 });
        let raw = if ch == 1 { img.into_luma8().into_raw() } else { img.into_rgb8().into_raw() };
        Some((raw, ch))
    } else {
        let raw = if stream.dict.has(b"Filter") {
            stream.decompressed_content().ok()?
        } else {
            stream.content.clone()
        };
        let ch = channels.unwrap_or(raw.len() as u64 / px);
        ((ch == 1 || ch == 3) && raw.len() as u64 == px * ch).then_some((raw, ch))
    }
}

/// lopdf 0.48 is inconsistent about the filter's return value: for top-level
/// objects it keeps the (in-place modified) `obj` and only checks for `None`;
/// for objects inside object streams it stores the returned value. Streams
/// never live in object streams, so they skip the (costly) clone.
fn take_object(id: ObjectId, obj: &mut Object) -> Option<(ObjectId, Object)> {
    match obj {
        Object::Stream(_) => Some((id, Object::Null)),
        _ => Some((id, obj.clone())),
    }
}

fn pass1_filter(id: ObjectId, obj: &mut Object) -> Option<(ObjectId, Object)> {
    if let Object::Stream(stream) = obj {
        if let Some((w, h, jpeg)) = quick_candidate(&stream.dict) {
            let cfg = TP_CONFIG.get().expect("two-pass config");
            let _lease = cfg.budget.lease(w as u64 * h as u64 * 3);
            if let Some((pixels, ch)) = decode_pixels(stream, w, h, jpeg, None) {
                let mut hasher = DefaultHasher::new();
                (w, h, ch, semantics(&stream.dict)).hash(&mut hasher);
                hasher.write(&pixels);
                TP_HASHES.lock().unwrap().push((id, hasher.finish()));
            }
        }
        if matches!(stream.dict.get(b"Subtype").and_then(Object::as_name), Ok(b"Image")) {
            stream.content = Vec::new();
        }
    }
    take_object(id, obj)
}

fn pass2_filter(id: ObjectId, obj: &mut Object) -> Option<(ObjectId, Object)> {
    let plan = TP_PLAN.get().expect("two-pass plan");
    if let (Object::Stream(stream), Some(action)) = (&mut *obj, plan.get(&id)) {
        match action {
            Action::DuplicateOf(_) => stream.content = Vec::new(),
            Action::Encode { placed, color } => {
                let cfg = TP_CONFIG.get().expect("two-pass config");
                let encoded = quick_candidate(&stream.dict).and_then(|(w, h, jpeg)| {
                    let _lease = cfg.budget.lease(w as u64 * h as u64 * color.channels());
                    let (pixels, _) = decode_pixels(stream, w, h, jpeg, Some(color.channels()))?;
                    to_jpeg(pixels, w, h, *color, *placed, cfg.dpi, cfg.max_px, cfg.quality, cfg.progressive)
                });
                match encoded {
                    Some((bytes, w, h)) if bytes.len() < stream.content.len() => {
                        set_jpeg(stream, bytes, w, h);
                        TP_RECOMPRESSED.fetch_add(1, Ordering::Relaxed);
                    }
                    _ => {
                        TP_NOT_SMALLER.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }
    }
    take_object(id, obj)
}

fn load_two_pass(buffer: &[u8], opts: &Opts, stats: &mut Stats) -> Result<Document> {
    TP_CONFIG
        .set(TwoPassConfig {
            dpi: opts.dpi,
            max_px: opts.max_px,
            quality: opts.quality,
            progressive: opts.progressive,
            budget: Budget::new(opts.mem_budget),
        })
        .ok()
        .context("two-pass config already set")?;

    // Pass 1: structure + placements + pixel hashes; image bytes never kept.
    let skeleton = Document::load_mem_with_options(buffer, LoadOptions::with_filter(pass1_filter))?;
    if skeleton.trailer.has(b"Encrypt") {
        eprintln!("encrypted PDF: skipped");
        process::exit(3);
    }
    let placements = image_placements(&skeleton);
    stats.images_total = skeleton
        .objects
        .values()
        .filter(|o| matches!(o, Object::Stream(s) if is_image(&skeleton, s)))
        .count() as u32;

    let mut groups: HashMap<u64, Vec<(ObjectId, ColorSpace)>> = HashMap::new();
    for (id, hash) in std::mem::take(&mut *TP_HASHES.lock().unwrap()) {
        let Ok(stream) = skeleton.get_object(id).and_then(Object::as_stream) else { continue };
        match color_space(&skeleton, &stream.dict) {
            Some(color) => groups.entry(hash).or_default().push((id, color)),
            None => *stats.skipped.entry("color space (CMYK/Indexed/other)").or_default() += 1,
        }
    }
    let mut plan = HashMap::new();
    for mut members in groups.into_values() {
        members.sort_by_key(|(id, _)| *id);
        let (rep, color) = members[0];
        let placed = members
            .iter()
            .filter_map(|(id, _)| placements.get(id))
            .fold(None, |acc: Option<(f32, f32)>, &(w, h)| Some(acc.map_or((w, h), |(a, b)| (a.max(w), b.max(h)))));
        plan.insert(rep, Action::Encode { placed, color });
        for &(id, _) in &members[1..] {
            plan.insert(id, Action::DuplicateOf(rep));
        }
    }
    drop(skeleton);
    TP_PLAN.set(plan).ok().context("two-pass plan already set")?;

    // Pass 2: real load; representatives re-encoded as they are parsed.
    let mut doc = Document::load_mem_with_options(buffer, LoadOptions::with_filter(pass2_filter))?;
    let remap: HashMap<ObjectId, ObjectId> = TP_PLAN
        .get()
        .unwrap()
        .iter()
        .filter_map(|(&id, action)| match action {
            Action::DuplicateOf(rep) => Some((id, *rep)),
            Action::Encode { .. } => None,
        })
        .collect();
    merge_objects(&mut doc, &remap);
    stats.pixel_deduped = remap.len();
    stats.recompressed = TP_RECOMPRESSED.load(Ordering::Relaxed);
    *stats.skipped.entry("not smaller after re-encode").or_default() += TP_NOT_SMALLER.load(Ordering::Relaxed) as u32;
    Ok(doc)
}

// ---------------------------------------------------------------- 3-5. images

fn process_images(doc: &mut Document, opts: &Opts, stats: &mut Stats) {
    let budget = Budget::new(opts.mem_budget);
    let placements = image_placements(doc);
    let jobs = collect_jobs(doc, stats);

    let keys: Vec<Option<u64>> = jobs.par_iter().map(|job| pixel_key(job, &budget)).collect();
    let mut groups: HashMap<u64, Vec<usize>> = HashMap::new();
    for (i, key) in keys.iter().enumerate() {
        match key {
            Some(k) => groups.entry(*k).or_default().push(i),
            None => *stats.skipped.entry("undecodable").or_default() += 1,
        }
    }

    // Each group: (representative job index, members, largest placement).
    let groups: Vec<(usize, Vec<usize>, Option<(f32, f32)>)> = groups
        .into_values()
        .map(|members| {
            let placed = members
                .iter()
                .filter_map(|&i| placements.get(&jobs[i].id))
                .fold(None, |acc: Option<(f32, f32)>, &(w, h)| {
                    Some(acc.map_or((w, h), |(a, b)| (a.max(w), b.max(h))))
                });
            (members[0], members, placed)
        })
        .collect();

    let encoded: Vec<Option<Encoded>> = groups
        .par_iter()
        .map(|(rep, _, placed)| encode(&jobs[*rep], *placed, opts, &budget))
        .collect();

    let mut remap = HashMap::new();
    for (rep, members, _) in &groups {
        for &m in &members[1..] {
            remap.insert(jobs[m].id, jobs[*rep].id);
        }
    }
    let not_smaller = encoded.iter().filter(|e| e.is_none()).count() as u32;
    drop(jobs);

    stats.pixel_deduped = remap.len();
    stats.recompressed = encoded.iter().filter(|e| e.is_some()).count();
    *stats.skipped.entry("not smaller after re-encode").or_default() += not_smaller;
    for enc in encoded.into_iter().flatten() {
        apply(doc, enc);
    }
    merge_objects(doc, &remap);
}

// ---------------------------------------------------------------- 6. streams

/// Re-deflate a non-image stream at level 9 (or deflate it if raw).
/// Returns bytes saved.
fn deflate_best(stream: &mut Stream) -> i64 {
    let dict = &stream.dict;
    if matches!(dict.get(b"Subtype").and_then(Object::as_name), Ok(b"Image"))
        || matches!(dict.get(b"Type").and_then(Object::as_name), Ok(b"XRef" | b"ObjStm"))
    {
        return 0;
    }
    let raw = match dict.get(b"Filter") {
        Err(_) if stream.allows_compression => stream.content.clone(),
        Ok(Object::Name(n)) if n == b"FlateDecode" && !dict.has(b"DecodeParms") => match stream.decompressed_content() {
            Ok(raw) => raw,
            Err(_) => return 0,
        },
        _ => return 0,
    };
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::best());
    if encoder.write_all(&raw).is_err() {
        return 0;
    }
    let Ok(out) = encoder.finish() else { return 0 };
    let saved = stream.content.len() as i64 - out.len() as i64;
    if saved <= 0 {
        return 0;
    }
    stream.dict.set("Filter", Object::Name(b"FlateDecode".to_vec()));
    stream.set_content(out);
    saved
}

fn recompress_streams(doc: &mut Document) -> i64 {
    doc.objects
        .par_iter_mut()
        .map(|(_, obj)| match obj {
            Object::Stream(stream) => deflate_best(stream),
            _ => 0,
        })
        .sum()
}

// ---------------------------------------------------------------- main

fn run(opts: &Opts) -> Result<()> {
    let started = Instant::now();
    if opts.two_pass && opts.images {
        let file = std::fs::File::open(&opts.input).with_context(|| format!("open {}", opts.input))?;
        let map = unsafe { memmap2::Mmap::map(&file) }.with_context(|| format!("mmap {}", opts.input))?;
        let mut stats = Stats::default();
        let mut doc = load_two_pass(&map, opts, &mut stats)?;
        stats.byte_deduped = dedupe_bytes(&mut doc);
        return finish(doc, opts, stats, started);
    }
    let mut doc = if opts.mmap {
        // File-backed pages instead of a heap copy of the whole input.
        let file = std::fs::File::open(&opts.input).with_context(|| format!("open {}", opts.input))?;
        let map = unsafe { memmap2::Mmap::map(&file) }.with_context(|| format!("mmap {}", opts.input))?;
        Document::load_mem(&map).with_context(|| format!("load {}", opts.input))?
    } else {
        Document::load(&opts.input).with_context(|| format!("load {}", opts.input))?
    };
    if doc.trailer.has(b"Encrypt") {
        eprintln!("encrypted PDF: skipped");
        process::exit(3);
    }

    let mut stats = Stats { byte_deduped: dedupe_bytes(&mut doc), ..Stats::default() };
    if opts.images {
        process_images(&mut doc, opts, &mut stats);
    }
    finish(doc, opts, stats, started)
}

fn finish(mut doc: Document, opts: &Opts, mut stats: Stats, started: Instant) -> Result<()> {
    doc.delete_zero_length_streams();
    doc.prune_objects();
    stats.flate_saved = recompress_streams(&mut doc);
    let mut save_options = SaveOptions::builder().use_object_streams(true).use_xref_streams(true).build();
    save_options.object_stream_config.compression_level = 9;
    save_options.object_stream_config.max_objects_per_stream = 200;
    let mut file = std::io::BufWriter::new(
        std::fs::File::create(&opts.output).with_context(|| format!("create {}", opts.output))?,
    );
    doc.save_with_options(&mut file, save_options).with_context(|| format!("save {}", opts.output))?;
    file.flush()?;

    let skipped = stats
        .skipped
        .iter()
        .map(|(k, v)| format!("\"{k}\":{v}"))
        .collect::<Vec<_>>()
        .join(",");
    println!(
        "{{\"byte_deduped\":{},\"pixel_deduped\":{},\"images_total\":{},\"recompressed\":{},\"flate_saved\":{},\"skipped\":{{{skipped}}},\"ms\":{}}}",
        stats.byte_deduped,
        stats.pixel_deduped,
        stats.images_total,
        stats.recompressed,
        stats.flate_saved,
        started.elapsed().as_millis()
    );
    Ok(())
}

fn main() {
    let opts = match parse_args() {
        Ok(o) => o,
        Err(e) => {
            eprintln!(
                "{e}\nusage: lopdf-compress <in.pdf> <out.pdf> [--dpi 150] [--quality 60] [--progressive] [--mem-mb 256] [--no-images]"
            );
            process::exit(2);
        }
    };
    if let Err(e) = run(&opts) {
        eprintln!("error: {e:#}");
        process::exit(1);
    }
}
