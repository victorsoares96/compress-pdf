//! PDF compression engine: lopdf + image (decode) + fast_image_resize +
//! jpeg-encoder + flate2. Measured against Ghostscript in `bench/`.
//!
//! Pipeline:
//!   1. Byte dedupe of identical image streams.
//!   2. Placement scan (CTM walk) to learn the drawn size of each image.
//!   3. Pixel dedupe: images with the same pixels collapse to one object.
//!   4. Downsample to `dpi` at placed size when over 1.5x the target.
//!      Images whose drawn size is not fully known keep their resolution.
//!   5. Re-encode: JPEG for photos, Flate for flat art and soft masks; keep
//!      only if smaller.
//!   6. Re-deflate other streams at level 9, prune, write object streams.
//!
//! 1-bit images have a path of their own, see `bilevel`. Opening, joining and
//! picking pages, metadata, version and encryption are in `document`.
//!
//! Left as they are in the output: Lab, DeviceN and JPEG 2000 images, 8-bit
//! images with an unusual /Decode array, and 2, 4 and 16-bit images.
//! Damaged files that would lose content and files past the work limits below
//! are refused with an error.

use std::{
    collections::{hash_map::DefaultHasher, BTreeMap, HashMap, HashSet},
    hash::{Hash, Hasher},
    io::{Cursor, Read, Write},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Condvar, Mutex,
    },
};

use fast_image_resize as fr;
use flate2::{read::ZlibDecoder, write::ZlibEncoder, Compression};
use image::{ImageFormat, ImageReader};
use jpeg_decoder::{Decoder as JpegDecoder, PixelFormat};
use jpeg_encoder::{ColorType, Encoder, SamplingFactor};
use lopdf::{
    xref::{XrefEntry, XrefRecovery},
    DecompressError, Dictionary, Document, Object, ObjectId, SaveOptions, Stream,
};
use rayon::prelude::*;

use crate::{
    bilevel,
    document::{self, Metadata},
};

pub(crate) const MIN_PIXELS: u64 = 64 * 64;
const DOWNSAMPLE_THRESHOLD: f32 = 1.5;
const MAX_FORM_DEPTH: usize = 8;

const MIB: u64 = 1024 * 1024;
/// Largest decoded object or cross-reference stream.
pub(crate) const MAX_OBJECT_STREAM_BYTES: usize = 64 * 1024 * 1024;
/// Largest decoded image; the `image` crate has the same limit for JPEG.
pub(crate) const MAX_IMAGE_BYTES: u64 = 512 * MIB;
/// Largest decoded content stream (page or form).
const MAX_CONTENT_BYTES: u64 = 256 * MIB;
/// Decoded content held at once by the placement scan, over all threads.
const MAX_LIVE_CONTENT_BYTES: u64 = 512 * MIB;
/// Content scanned per document. A form counts each time it is drawn, so
/// nested forms cannot multiply into endless work.
const MAX_SCANNED_BYTES: u64 = 2048 * MIB;
/// Charged per scanned stream, so tiny forms are bounded too.
const MIN_SCAN_CHARGE: u64 = 1024;
/// Largest palette: 256 entries, with room for padding.
const MAX_PALETTE_BYTES: usize = 64 * 1024;
/// Decoded bytes re-deflated per stream and per document.
const MAX_DEFLATE_STREAM_BYTES: u64 = 512 * MIB;
const MAX_DEFLATE_TOTAL_BYTES: u64 = 4096 * MIB;
/// From this quality on, JPEGs keep full chroma, like Ghostscript's /printer.
const FULL_CHROMA_QUALITY: u8 = 75;

type Matrix = [f32; 6];
const IDENTITY: Matrix = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];

/// Engine settings (the JS layer maps presets to these).
#[derive(Clone, Debug, Default)]
pub struct Options {
    /// Target image resolution at placed size. `None` keeps the resolution.
    pub dpi: Option<f32>,
    /// JPEG quality 1-100.
    pub quality: u8,
    /// Bytes of decoded pixels held at once across worker threads.
    pub mem_budget: u64,
    /// false = lossless only (dedupe + deflate + object streams).
    pub images: bool,
    /// Password that opens the input.
    pub password: Option<String>,
    /// Protect the output with `password`.
    pub keep_password: bool,
    /// PDF version of the output. `None` keeps the newest of input and 1.5.
    pub version: Option<f32>,
    /// Pages to keep, 1-based, in output order.
    pub pages: Option<Vec<u32>>,
    pub metadata: Metadata,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum ColorSpace {
    /// One sample per pixel, of gray or of a single ink.
    Gray,
    Rgb,
    Cmyk,
}

impl ColorSpace {
    fn channels(self) -> u64 {
        match self {
            ColorSpace::Gray => 1,
            ColorSpace::Rgb => 3,
            ColorSpace::Cmyk => 4,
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
    semantics: Vec<u8>,
    /// Used as the /SMask of another image: must stay lossless.
    soft_mask: bool,
    /// For an Indexed image. `color` is then the color of the palette.
    palette: Option<Palette>,
}

/// The colors of an Indexed image.
struct Palette {
    /// Color space of the entries, for the image once it has no palette.
    base: Object,
    /// Entries, one after another.
    colors: Vec<u8>,
}

impl Job<'_> {
    /// Rough peak bytes while this image is being processed.
    fn cost(&self) -> u64 {
        let decoded = self.width as u64 * self.height as u64 * self.color.channels();
        // An Indexed image is held as indices and as colors.
        let indices = if self.palette.is_some() { self.width as u64 * self.height as u64 } else { 0 };
        decoded + decoded / 4 + indices
    }
}

pub(crate) struct Encoded {
    pub id: ObjectId,
    pub width: u32,
    pub height: u32,
    pub bytes: Vec<u8>,
    pub filter: &'static [u8],
    /// New color space, when the pixels are no longer in the old one.
    pub color_space: Option<Object>,
}

/// Counting semaphore over bytes of decoded pixels held at once.
pub(crate) struct Budget {
    used: Mutex<u64>,
    freed: Condvar,
    cap: u64,
}

pub(crate) struct Lease<'a> {
    budget: &'a Budget,
    bytes: u64,
}

impl Budget {
    fn new(cap: u64) -> Self {
        Self { used: Mutex::new(0), freed: Condvar::new(), cap }
    }

    /// Blocks until `bytes` fit. An image larger than the whole cap runs alone.
    pub fn lease(&self, bytes: u64) -> Lease<'_> {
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

#[derive(Default, Debug)]
pub struct Stats {
    pub byte_deduped: usize,
    pub pixel_deduped: usize,
    pub images_total: u32,
    pub recompressed: usize,
    pub flate_saved: i64,
    pub skipped: BTreeMap<&'static str, u32>,
}

// ---------------------------------------------------------------- helpers

pub(crate) fn deref<'a>(doc: &'a Document, obj: &'a Object) -> &'a Object {
    match obj {
        Object::Reference(id) => doc.get_object(*id).unwrap_or(obj),
        _ => obj,
    }
}

pub(crate) fn name<'a>(doc: &'a Document, dict: &'a Dictionary, key: &[u8]) -> Option<&'a [u8]> {
    deref(doc, dict.get(key).ok()?).as_name().ok()
}

pub(crate) fn int(doc: &Document, dict: &Dictionary, key: &[u8]) -> Option<i64> {
    deref(doc, dict.get(key).ok()?).as_i64().ok()
}

pub(crate) fn is_image(doc: &Document, stream: &Stream) -> bool {
    name(doc, &stream.dict, b"Subtype") == Some(b"Image")
}

/// Exact, unambiguous bytes of an object, for comparing objects. lopdf's
/// `Debug` output is lossy: it replaces bytes that are not valid UTF-8.
fn write_exact(obj: &Object, out: &mut Vec<u8>) {
    fn bytes(tag: u8, data: &[u8], out: &mut Vec<u8>) {
        out.push(tag);
        out.extend_from_slice(&(data.len() as u64).to_le_bytes());
        out.extend_from_slice(data);
    }
    match obj {
        Object::Null => out.push(b'0'),
        Object::Boolean(v) => out.extend_from_slice(&[b'b', u8::from(*v)]),
        Object::Integer(v) => {
            out.push(b'i');
            out.extend_from_slice(&v.to_le_bytes());
        }
        Object::Real(v) => {
            out.push(b'r');
            out.extend_from_slice(&v.to_le_bytes());
        }
        Object::Name(v) => bytes(b'n', v, out),
        Object::String(v, _) => bytes(b's', v, out),
        Object::Array(items) => {
            bytes(b'a', &(items.len() as u64).to_le_bytes(), out);
            items.iter().for_each(|item| write_exact(item, out));
        }
        Object::Dictionary(dict) => write_exact_dict(dict, &[], out),
        Object::Stream(stream) => {
            write_exact_dict(&stream.dict, &[], out);
            bytes(b'c', &stream.content, out);
        }
        Object::Reference((id, generation)) => {
            out.push(b'R');
            out.extend_from_slice(&id.to_le_bytes());
            out.extend_from_slice(&generation.to_le_bytes());
        }
    }
}

fn write_exact_dict(dict: &Dictionary, skip: &[&[u8]], out: &mut Vec<u8>) {
    let mut entries: Vec<_> = dict.iter().filter(|(key, _)| !skip.contains(&key.as_slice())).collect();
    entries.sort_by_key(|(key, _)| *key);
    out.push(b'd');
    out.extend_from_slice(&(entries.len() as u64).to_le_bytes());
    for (key, value) in entries {
        write_exact(&Object::Name(key.clone()), out);
        write_exact(value, out);
    }
}

fn exact_dict(dict: &Dictionary, skip: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    write_exact_dict(dict, skip, &mut out);
    out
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
        let mut first: HashMap<(Vec<u8>, &[u8]), ObjectId> = HashMap::new();
        let mut remap = HashMap::new();
        for (&id, obj) in &doc.objects {
            let Object::Stream(stream) = obj else { continue };
            if !is_image(doc, stream) {
                continue;
            }
            let key = (exact_dict(&stream.dict, &[]), stream.content.as_slice());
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

pub(crate) type Placements = HashMap<ObjectId, (f32, f32)>;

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

/// Limits shared by every thread of one placement scan.
#[derive(Default)]
struct ScanLimits {
    scanned: AtomicU64,
    live: AtomicU64,
    /// `live` ran out at least once.
    crowded: AtomicBool,
}

/// Decoded content, counted in `ScanLimits::live` while it exists.
struct Content<'a> {
    bytes: Vec<u8>,
    held: u64,
    limits: &'a ScanLimits,
}

impl Drop for Content<'_> {
    fn drop(&mut self) {
        self.limits.live.fetch_sub(self.held, Ordering::Relaxed);
    }
}

fn too_complex(what: &str) -> Error {
    Error::Pdf(format!("too complex: {what}"))
}

impl ScanLimits {
    /// Count `bytes` as held, or fail. Never blocks: a thread already holds
    /// the content of the enclosing page while it decodes a form.
    fn hold(&self, bytes: u64) -> Result<Content<'_>, Error> {
        if self.live.fetch_add(bytes, Ordering::Relaxed) + bytes > MAX_LIVE_CONTENT_BYTES {
            self.live.fetch_sub(bytes, Ordering::Relaxed);
            self.crowded.store(true, Ordering::Relaxed);
            return Err(too_complex("content streams need too much memory"));
        }
        Ok(Content { bytes: Vec::new(), held: bytes, limits: self })
    }

    /// Run `decode(limit)` with memory accounted for: a small limit first,
    /// which nearly every stream fits, then the full one.
    fn decode(
        &self,
        encoded_len: usize,
        decode: impl Fn(usize) -> lopdf::Result<Vec<u8>>,
    ) -> Result<Content<'_>, Error> {
        let usual = (encoded_len as u64 * 16).clamp(MIB, MAX_CONTENT_BYTES);
        for limit in [usual, MAX_CONTENT_BYTES] {
            let mut content = self.hold(limit)?;
            match decode(limit as usize) {
                Ok(bytes) => {
                    let unused = limit.saturating_sub(bytes.len() as u64);
                    content.held -= unused;
                    self.live.fetch_sub(unused, Ordering::Relaxed);
                    content.bytes = bytes;
                    let charge = (content.bytes.len() as u64).max(MIN_SCAN_CHARGE);
                    if self.scanned.fetch_add(charge, Ordering::Relaxed) + charge > MAX_SCANNED_BYTES {
                        return Err(too_complex("too much page content"));
                    }
                    return Ok(content);
                }
                Err(lopdf::Error::Decompress(DecompressError::MemoryLimitExceeded { .. })) => {}
                // Unreadable content draws nothing here; it is written back as it was.
                Err(_) => return Ok(content),
            }
        }
        Err(too_complex("a content stream is too large"))
    }
}

/// What the scan of one page (or of all pages, merged) found.
#[derive(Default)]
struct Scan {
    /// Largest on-page size, in inches (along image x, along image y), at
    /// which each image XObject is drawn.
    placed: Placements,
    /// Forms whose content was walked.
    forms: HashSet<ObjectId>,
}

struct Scanner<'a> {
    doc: &'a Document,
    limits: &'a ScanLimits,
    /// Forms being drawn right now, outermost first.
    open: Vec<ObjectId>,
    found: Scan,
}

impl Scanner<'_> {
    fn content(&mut self, bytes: &[u8], resources: &[&Dictionary], base: Matrix) -> Result<(), Error> {
        let mut stack = Vec::new();
        let mut ctm = base;
        let mut failed = None;
        for_each_op(bytes, |op, nums, last_name| match op {
            _ if failed.is_some() => {}
            b"q" => stack.push(ctm),
            b"Q" => ctm = stack.pop().unwrap_or(base),
            b"cm" if nums.len() >= 6 => {
                let m: Matrix = nums[nums.len() - 6..].try_into().unwrap();
                ctm = mul(&m, &ctm);
            }
            b"Do" => {
                if let Some(id) = last_name.and_then(|key| xobject_id(self.doc, resources, key)) {
                    failed = self.draw(id, resources, &ctm).err();
                }
            }
            _ => {}
        });
        failed.map_or(Ok(()), Err)
    }

    fn draw(&mut self, id: ObjectId, resources: &[&Dictionary], ctm: &Matrix) -> Result<(), Error> {
        let doc = self.doc;
        let Ok(stream) = doc.get_object(id).and_then(Object::as_stream) else { return Ok(()) };
        match name(doc, &stream.dict, b"Subtype") {
            Some(b"Image") => {
                let w = ctm[0].hypot(ctm[1]) / 72.0;
                let h = ctm[2].hypot(ctm[3]) / 72.0;
                grow(&mut self.found.placed, id, (w, h));
            }
            // A form may not draw itself, directly or through others.
            Some(b"Form") if self.open.len() < MAX_FORM_DEPTH && !self.open.contains(&id) => {
                let form_matrix =
                    stream.dict.get(b"Matrix").ok().and_then(|m| matrix_of(doc, m)).unwrap_or(IDENTITY);
                let own = stream.dict.get(b"Resources").ok().and_then(|r| deref(doc, r).as_dict().ok());
                let mut form_resources: Vec<&Dictionary> = own.into_iter().collect();
                form_resources.extend_from_slice(resources);
                let body = self
                    .limits
                    .decode(stream.content.len(), |limit| stream.decompressed_content_with_limit(limit))?;
                self.found.forms.insert(id);
                self.open.push(id);
                let result = self.content(&body.bytes, &form_resources, mul(&form_matrix, ctm));
                self.open.pop();
                result?;
            }
            _ => {}
        }
        Ok(())
    }
}

fn grow(placed: &mut Placements, id: ObjectId, (w, h): (f32, f32)) {
    let entry = placed.entry(id).or_insert((0.0, 0.0));
    entry.0 = entry.0.max(w);
    entry.1 = entry.1.max(h);
}

fn merge_scans(mut a: Scan, b: Scan) -> Scan {
    b.placed.into_iter().for_each(|(id, size)| grow(&mut a.placed, id, size));
    a.forms.extend(b.forms);
    a
}

/// `/UserUnit` of a page: how many 1/72 inch units one user space unit is.
fn user_unit(doc: &Document, page_id: ObjectId) -> f32 {
    doc.get_dictionary(page_id)
        .ok()
        .and_then(|page| page.get(b"UserUnit").ok())
        .and_then(|unit| deref(doc, unit).as_float().ok())
        .filter(|unit| unit.is_finite() && *unit > 0.0)
        .unwrap_or(1.0)
}

fn scan_page(doc: &Document, page_id: ObjectId, limits: &ScanLimits) -> Result<Scan, Error> {
    let Ok((own, inherited)) = doc.get_page_resources(page_id) else { return Ok(Scan::default()) };
    let mut resources: Vec<&Dictionary> = own.into_iter().collect();
    resources.extend(inherited.iter().filter_map(|id| doc.get_dictionary(*id).ok()));
    let encoded_len = doc
        .get_page_contents(page_id)
        .iter()
        .filter_map(|id| doc.get_object(*id).and_then(Object::as_stream).ok())
        .map(|stream| stream.content.len())
        .sum();
    let body = limits.decode(encoded_len, |limit| doc.get_page_content_with_limit(page_id, limit))?;
    let unit = user_unit(doc, page_id);
    let mut scanner = Scanner { doc, limits, open: Vec::new(), found: Scan::default() };
    scanner.content(&body.bytes, &resources, [unit, 0.0, 0.0, unit, 0.0, 0.0])?;
    Ok(scanner.found)
}

/// Images that something the scan does not walk may draw: tiling patterns,
/// annotation appearances, soft mask groups, Type 3 glyphs, very deep forms.
/// Their real size is unknown, even if a page also draws them.
fn images_drawn_elsewhere(doc: &Document, walked: &HashSet<ObjectId>) -> HashSet<ObjectId> {
    let mut images = HashSet::new();
    let mut seen = HashSet::new();
    let mut pending: Vec<&Dictionary> = doc
        .objects
        .iter()
        .filter_map(|(id, obj)| match obj {
            Object::Stream(stream) if !walked.contains(id) => Some(&stream.dict),
            Object::Dictionary(dict) if name(doc, dict, b"Subtype") == Some(b"Type3") => Some(dict),
            _ => None,
        })
        .collect();
    while let Some(dict) = pending.pop() {
        let xobjects = dict
            .get(b"Resources")
            .ok()
            .and_then(|r| deref(doc, r).as_dict().ok())
            .and_then(|r| r.get(b"XObject").ok())
            .and_then(|x| deref(doc, x).as_dict().ok());
        let Some(xobjects) = xobjects else { continue };
        for id in xobjects.iter().filter_map(|(_, o)| o.as_reference().ok()) {
            let Ok(stream) = doc.get_object(id).and_then(Object::as_stream) else { continue };
            if is_image(doc, stream) {
                images.insert(id);
            } else if seen.insert(id) {
                pending.push(&stream.dict);
            }
        }
    }
    images
}

fn scan_pages(doc: &Document, pages: &[ObjectId]) -> Result<Scan, Error> {
    let limits = ScanLimits::default();
    let scan = pages
        .par_iter()
        .map(|&page_id| scan_page(doc, page_id, &limits))
        .try_reduce(Scan::default, |a, b| Ok(merge_scans(a, b)));
    if scan.is_ok() || !limits.crowded.into_inner() {
        return scan;
    }
    // Heavy pages did not fit in memory side by side. One at a time, the
    // outcome depends only on the file, not on timing.
    let limits = ScanLimits::default();
    pages.iter().try_fold(Scan::default(), |found, &page_id| {
        Ok(merge_scans(found, scan_page(doc, page_id, &limits)?))
    })
}

/// Drawn size of every image for which it is fully known, and the soft masks.
fn image_placements(doc: &Document) -> Result<(Placements, HashSet<ObjectId>), Error> {
    let pages: Vec<ObjectId> = doc.get_pages().into_values().collect();
    let scan = scan_pages(doc, &pages)?;
    let mut placed = scan.placed;
    let mut unknown = images_drawn_elsewhere(doc, &scan.forms);

    // A soft mask covers its image, so it is drawn at that image's size.
    let mut soft_masks = HashSet::new();
    let mut mask_sizes = Placements::new();
    for (&id, obj) in &doc.objects {
        let Object::Stream(stream) = obj else { continue };
        let Some(mask_id) = stream.dict.get(b"SMask").ok().and_then(|o| o.as_reference().ok()) else { continue };
        if !is_image(doc, stream) {
            continue;
        }
        let Ok(mask) = doc.get_object(mask_id).and_then(Object::as_stream) else { continue };
        soft_masks.insert(mask_id);
        // /Matte needs the mask and its image to have the same pixel size.
        if mask.dict.has(b"Matte") {
            unknown.insert(id);
            unknown.insert(mask_id);
        }
        match placed.get(&id) {
            Some(&size) if !unknown.contains(&id) => grow(&mut mask_sizes, mask_id, size),
            _ => {
                unknown.insert(mask_id);
            }
        }
    }
    mask_sizes.into_iter().for_each(|(id, size)| grow(&mut placed, id, size));
    placed.retain(|id, _| !unknown.contains(id));
    Ok((placed, soft_masks))
}

// ---------------------------------------------------------------- candidates

fn color_space_of(doc: &Document, space: &Object) -> Option<ColorSpace> {
    match deref(doc, space) {
        Object::Name(n) => match n.as_slice() {
            b"DeviceGray" | b"G" => Some(ColorSpace::Gray),
            b"DeviceRGB" | b"RGB" => Some(ColorSpace::Rgb),
            b"DeviceCMYK" | b"CMYK" => Some(ColorSpace::Cmyk),
            _ => None,
        },
        Object::Array(items) => match deref(doc, items.first()?).as_name().ok()? {
            b"CalGray" | b"Separation" => Some(ColorSpace::Gray),
            b"CalRGB" => Some(ColorSpace::Rgb),
            b"ICCBased" => {
                let profile = deref(doc, items.get(1)?).as_stream().ok()?;
                match int(doc, &profile.dict, b"N")? {
                    1 => Some(ColorSpace::Gray),
                    3 => Some(ColorSpace::Rgb),
                    4 => Some(ColorSpace::Cmyk),
                    _ => None,
                }
            }
            _ => None,
        },
        _ => None,
    }
}

fn color_space(doc: &Document, dict: &Dictionary) -> Option<ColorSpace> {
    color_space_of(doc, dict.get(b"ColorSpace").ok()?)
}

/// The palette of an Indexed image and the color of its entries.
fn palette(doc: &Document, dict: &Dictionary) -> Option<(ColorSpace, Palette)> {
    let items = deref(doc, dict.get(b"ColorSpace").ok()?).as_array().ok()?;
    let [family, base, _highest, lookup] = items.as_slice() else { return None };
    if !matches!(deref(doc, family).as_name().ok()?, b"Indexed" | b"I") {
        return None;
    }
    let color = color_space_of(doc, base)?;
    let colors = match deref(doc, lookup) {
        Object::String(bytes, _) => bytes.clone(),
        Object::Stream(stream) if stream.dict.has(b"Filter") => {
            stream.decompressed_content_with_limit(MAX_PALETTE_BYTES).ok()?
        }
        Object::Stream(stream) => stream.content.clone(),
        _ => return None,
    };
    Some((color, Palette { base: base.clone(), colors }))
}

/// Whether /Decode is absent, or maps the samples as they are or inverted. It
/// stays in the dictionary, so any other linear map would do too, but a
/// narrow one could make small losses visible.
fn has_plain_decode(doc: &Document, dict: &Dictionary) -> bool {
    let Ok(decode) = dict.get(b"Decode") else { return true };
    let Ok(items) = deref(doc, decode).as_array() else { return false };
    let values: Vec<f32> = items.iter().filter_map(|o| deref(doc, o).as_float().ok()).collect();
    let all = |pair: [f32; 2]| values.chunks(2).all(|found| found == pair);
    values.len() == items.len() && (all([0.0, 1.0]) || all([1.0, 0.0]))
}

/// Samples per pixel, when that is certain.
pub(crate) fn color_space_channels(doc: &Document, dict: &Dictionary) -> Option<u64> {
    if let Some(color) = color_space(doc, dict) {
        return Some(color.channels());
    }
    let items = deref(doc, dict.get(b"ColorSpace").ok()?).as_array().ok()?;
    matches!(deref(doc, items.first()?).as_name().ok()?, b"Indexed" | b"I").then_some(1)
}

pub(crate) fn filters(doc: &Document, dict: &Dictionary) -> Vec<Vec<u8>> {
    match dict.get(b"Filter").map(|o| deref(doc, o)) {
        Ok(Object::Name(n)) => vec![n.clone()],
        Ok(Object::Array(items)) => items
            .iter()
            .filter_map(|o| deref(doc, o).as_name().ok().map(<[u8]>::to_vec))
            .collect(),
        _ => Vec::new(),
    }
}

fn semantics(dict: &Dictionary) -> Vec<u8> {
    exact_dict(dict, &[b"Filter", b"DecodeParms", b"Length", b"Width", b"Height"])
}

/// Whether /ColorTransform asks for something the decoder cannot be told: a
/// JPEG without an Adobe marker stored as plain RGB (0), or as YCCK (1).
fn overrides_color_transform(doc: &Document, dict: &Dictionary, color: ColorSpace) -> bool {
    let Ok(parms) = dict.get(b"DecodeParms").map(|o| deref(doc, o)) else { return false };
    let parms = match parms {
        Object::Array(items) => items.first().map(|o| deref(doc, o)),
        other => Some(other),
    };
    let transform = parms.and_then(|o| o.as_dict().ok()).and_then(|d| int(doc, d, b"ColorTransform"));
    match color {
        ColorSpace::Cmyk => transform.is_some_and(|t| t != 0),
        _ => transform == Some(0),
    }
}

fn collect_jobs<'a>(doc: &'a Document, soft_masks: &HashSet<ObjectId>, stats: &mut Stats) -> Vec<Job<'a>> {
    let mut jobs = Vec::new();
    for (&id, obj) in &doc.objects {
        let Object::Stream(stream) = obj else { continue };
        if !is_image(doc, stream) {
            continue;
        }
        stats.images_total += 1;
        let dict = &stream.dict;
        let mut skip = |reason| *stats.skipped.entry(reason).or_default() += 1;

        if bilevel::is_bilevel(doc, dict) {
            continue;
        }
        if !has_plain_decode(doc, dict) {
            skip("/Decode array");
            continue;
        }
        // A color key compares exact sample values: any lossy change breaks it.
        if matches!(dict.get(b"Mask").map(|o| deref(doc, o)), Ok(Object::Array(_))) {
            skip("color key mask");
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
        let (Ok(width), Ok(height)) = (u32::try_from(w), u32::try_from(h)) else {
            skip("no size");
            continue;
        };
        let pixels = u64::from(width) * u64::from(height);
        if pixels < MIN_PIXELS {
            skip("tiny");
            continue;
        }
        let palette = palette(doc, dict);
        let Some(color) = palette.as_ref().map(|(color, _)| *color).or_else(|| color_space(doc, dict)) else {
            skip("color space");
            continue;
        };
        let palette = palette.map(|(_, palette)| palette);
        // /Decode maps the indices, not the colors.
        if palette.is_some() && dict.has(b"Decode") {
            skip("/Decode array");
            continue;
        }
        if pixels.saturating_mul(color.channels()) > MAX_IMAGE_BYTES {
            skip("too large");
            continue;
        }
        let f = filters(doc, dict);
        let source = match f.iter().map(Vec::as_slice).collect::<Vec<_>>().as_slice() {
            [b"DCTDecode"] if palette.is_none() => Source::Jpeg,
            [] | [b"FlateDecode"] => Source::Raw,
            _ => {
                skip("filter (JPX/chain)");
                continue;
            }
        };
        if matches!(source, Source::Jpeg) && overrides_color_transform(doc, dict, color) {
            skip("/ColorTransform");
            continue;
        }
        jobs.push(Job {
            id,
            width,
            height,
            color,
            source,
            stream,
            semantics: semantics(dict),
            soft_mask: soft_masks.contains(&id),
            palette,
        });
    }
    jobs
}

// ---------------------------------------------------------------- pixels

/// Pixels of a CMYK JPEG, as a PDF reader sees them before /Decode.
pub(crate) fn decode_cmyk_jpeg(bytes: &[u8], width: u32, height: u32) -> Option<Vec<u8>> {
    let mut decoder = JpegDecoder::new(bytes);
    decoder.set_max_decoding_buffer_size(MAX_IMAGE_BYTES as usize);
    decoder.read_info().ok()?;
    let info = decoder.info()?;
    if (u32::from(info.width), u32::from(info.height), info.pixel_format) != (width, height, PixelFormat::CMYK32) {
        return None;
    }
    let mut pixels = decoder.decode().ok()?;
    // The decoder follows Photoshop and returns ink inverted.
    pixels.iter_mut().for_each(|ink| *ink = 255 - *ink);
    Some(pixels)
}

/// Samples as stored, tightly packed: colors, or indices with a palette.
fn decode(job: &Job) -> Option<Vec<u8>> {
    let channels = if job.palette.is_some() { 1 } else { job.color.channels() };
    let expected = job.width as u64 * job.height as u64 * channels;
    let pixels = match job.source {
        Source::Jpeg if job.color == ColorSpace::Cmyk => {
            decode_cmyk_jpeg(&job.stream.content, job.width, job.height)?
        }
        Source::Jpeg => {
            let reader = || ImageReader::with_format(Cursor::new(&job.stream.content), ImageFormat::Jpeg);
            // Check the real size before decoding: the dictionary may lie.
            if reader().into_dimensions().ok()? != (job.width, job.height) {
                return None;
            }
            let img = reader().decode().ok()?;
            match job.color {
                ColorSpace::Gray => img.into_luma8().into_raw(),
                _ => img.into_rgb8().into_raw(),
            }
        }
        Source::Raw if job.stream.dict.has(b"Filter") => {
            // PNG predictors add one byte per row before they are undone.
            let limit = expected + u64::from(job.height);
            job.stream.decompressed_content_with_limit(limit as usize).ok()?
        }
        Source::Raw => job.stream.content.clone(),
    };
    (pixels.len() as u64 == expected).then_some(pixels)
}

/// The color of every pixel. `None` when an index is past the palette.
fn look_up(indices: &[u8], palette: &Palette, color: ColorSpace) -> Option<Vec<u8>> {
    let channels = color.channels() as usize;
    let mut colors = Vec::with_capacity(indices.len() * channels);
    for &index in indices {
        let at = usize::from(index) * channels;
        colors.extend_from_slice(palette.colors.get(at..at + channels)?);
    }
    Some(colors)
}

fn pixel_key(job: &Job, budget: &Budget) -> Option<u64> {
    let _lease = budget.lease(job.cost());
    let pixels = decode(job)?;
    let mut h = DefaultHasher::new();
    (job.width, job.height, job.color, &job.semantics).hash(&mut h);
    h.write(&pixels);
    Some(h.finish())
}

/// Pixel size that brings an image down to `dpi` at its placed size, or `None`
/// when that size is unknown or the image is not over-resolved by `threshold`.
pub(crate) fn downsample_size(
    width: u32,
    height: u32,
    placed: Option<(f32, f32)>,
    dpi: f32,
    threshold: f32,
) -> Option<(u32, u32)> {
    let (w_in, h_in) = placed.filter(|(w, h)| *w > 0.0 && *h > 0.0)?;
    let scale = (w_in * dpi / width as f32).max(h_in * dpi / height as f32);
    let scaled = |n: u32| ((n as f32 * scale).round() as u32).max(1);
    (scale * threshold < 1.0).then(|| (scaled(width), scaled(height)))
}

/// Screenshots, diagrams, logos: mostly runs of one exact color, with hard
/// edges between them. JPEG smears those edges, so such images stay lossless.
/// A photo on a plain background has runs too, but its other steps are small.
fn is_flat_art(pixels: &[u8], width: u32, color: ColorSpace) -> bool {
    const HARD_STEP: u8 = 24;
    let channels = color.channels() as usize;
    let (mut same, mut soft, mut hard) = (0u64, 0u64, 0u64);
    for row in pixels.chunks_exact(width as usize * channels) {
        for (left, right) in row.chunks_exact(channels).zip(row.chunks_exact(channels).skip(1)) {
            let step = left.iter().zip(right).map(|(a, b)| a.abs_diff(*b)).max().unwrap_or(0);
            match step {
                0 => same += 1,
                1..HARD_STEP => soft += 1,
                _ => hard += 1,
            }
        }
    }
    same >= soft + hard && hard * 2 >= soft
}

fn resize(pixels: Vec<u8>, w: u32, h: u32, nw: u32, nh: u32, color: ColorSpace) -> Option<Vec<u8>> {
    let pixel_type = match color {
        ColorSpace::Gray => fr::PixelType::U8,
        ColorSpace::Rgb => fr::PixelType::U8x3,
        ColorSpace::Cmyk => fr::PixelType::U8x4,
    };
    let src = fr::images::Image::from_vec_u8(w, h, pixels, pixel_type).ok()?;
    let mut dst = fr::images::Image::new(nw, nh, pixel_type);
    // The fourth channel is black ink, not alpha.
    let options = fr::ResizeOptions::new()
        .resize_alg(fr::ResizeAlg::Convolution(fr::FilterType::CatmullRom))
        .use_alpha(false);
    fr::Resizer::new().resize(&src, &mut dst, &options).ok()?;
    Some(dst.into_vec())
}

fn to_jpeg(pixels: &[u8], w: u32, h: u32, color: ColorSpace, quality: u8) -> Option<Vec<u8>> {
    let (w16, h16) = (u16::try_from(w).ok()?, u16::try_from(h).ok()?);
    let mut bytes = Vec::new();
    let mut encoder = Encoder::new(&mut bytes, quality);
    encoder.set_optimized_huffman_tables(true);
    encoder.set_sampling_factor(if quality >= FULL_CHROMA_QUALITY {
        SamplingFactor::R_4_4_4
    } else {
        SamplingFactor::R_4_2_0
    });
    match color {
        ColorSpace::Gray => encoder.encode(pixels, w16, h16, ColorType::Luma).ok()?,
        ColorSpace::Rgb => encoder.encode(pixels, w16, h16, ColorType::Rgb).ok()?,
        ColorSpace::Cmyk => {
            // The encoder follows Photoshop and stores ink inverted.
            let light: Vec<u8> = pixels.iter().map(|ink| 255 - ink).collect();
            encoder.encode(&light, w16, h16, ColorType::CmykAsYcck).ok()?;
        }
    }
    Some(bytes)
}

fn to_flate(pixels: &[u8]) -> Option<Vec<u8>> {
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::best());
    encoder.write_all(pixels).ok()?;
    encoder.finish().ok()
}

/// Downsample (if over-resolved for its placement) and encode. `None` when
/// the result is not smaller than the original.
fn encode(job: &Job, placed: Option<(f32, f32)>, opts: &Options, budget: &Budget) -> Option<Encoded> {
    let _lease = budget.lease(job.cost());
    let mut pixels = decode(job)?;
    let (mut width, mut height) = (job.width, job.height);
    let (mut indices, mut color_space) = (None, None);
    if let Some(palette) = &job.palette {
        let colors = look_up(&pixels, palette, job.color)?;
        indices = Some(std::mem::replace(&mut pixels, colors));
    }
    let lossless =
        job.soft_mask || (matches!(job.source, Source::Raw) && is_flat_art(&pixels, job.width, job.color));
    let smaller = opts.dpi.and_then(|dpi| downsample_size(width, height, placed, dpi, DOWNSAMPLE_THRESHOLD));
    if let Some((nw, nh)) = smaller {
        pixels = resize(pixels, width, height, nw, nh, job.color)?;
        (width, height) = (nw, nh);
    }
    if lossless && smaller.is_none() {
        // Nothing blended new colors in, so the palette can stay.
        if let Some(indices) = indices.take() {
            pixels = indices;
        }
    } else {
        color_space = job.palette.as_ref().map(|palette| palette.base.clone());
    }
    let (filter, bytes): (&'static [u8], _) = if lossless {
        (b"FlateDecode", to_flate(&pixels)?)
    } else {
        (b"DCTDecode", to_jpeg(&pixels, width, height, job.color, opts.quality)?)
    };
    (bytes.len() < job.stream.content.len()).then_some(Encoded {
        id: job.id,
        width,
        height,
        bytes,
        filter,
        color_space,
    })
}

fn apply(doc: &mut Document, enc: Encoded) {
    let Ok(Object::Stream(stream)) = doc.get_object_mut(enc.id) else { return };
    stream.dict.set("Filter", Object::Name(enc.filter.to_vec()));
    stream.dict.remove(b"DecodeParms");
    stream.dict.set("Width", Object::Integer(enc.width.into()));
    stream.dict.set("Height", Object::Integer(enc.height.into()));
    if let Some(color_space) = enc.color_space {
        stream.dict.set("ColorSpace", color_space);
    }
    stream.set_content(enc.bytes);
}

// ---------------------------------------------------------------- 3-5. images

type Group = (usize, Vec<usize>, Option<(f32, f32)>);

fn process_images(doc: &mut Document, opts: &Options, stats: &mut Stats) -> Result<(), Error> {
    let budget = Budget::new(opts.mem_budget);
    let (placements, soft_masks) = image_placements(doc)?;
    let one_bit = bilevel::recompress(doc, &placements, opts.dpi, &budget);
    let jobs = collect_jobs(doc, &soft_masks, stats);

    let keys: Vec<Option<u64>> = jobs.par_iter().map(|job| pixel_key(job, &budget)).collect();
    let mut groups: HashMap<u64, Vec<usize>> = HashMap::new();
    for (i, key) in keys.iter().enumerate() {
        match key {
            Some(k) => groups.entry(*k).or_default().push(i),
            None => *stats.skipped.entry("undecodable").or_default() += 1,
        }
    }

    // Each group: (representative job index, members, largest placement).
    let groups: Vec<Group> = groups
        .into_values()
        .map(|members| {
            // One member of unknown size makes the size of the group unknown.
            let placed = members
                .iter()
                .map(|&i| placements.get(&jobs[i].id).copied())
                .reduce(|a, b| a.zip(b).map(|((w, h), (w2, h2))| (w.max(w2), h.max(h2))))
                .flatten();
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
    stats.recompressed = encoded.iter().filter(|e| e.is_some()).count() + one_bit.len();
    *stats.skipped.entry("not smaller after re-encode").or_default() += not_smaller;
    for enc in encoded.into_iter().flatten().chain(one_bit) {
        apply(doc, enc);
    }
    merge_objects(doc, &remap);
    Ok(())
}

// ---------------------------------------------------------------- 6. streams

/// Deflate `raw` at level 9 without ever holding its decoded bytes. `None`
/// when it cannot be read, passes a limit, or does not end up under `max_len`.
pub(crate) fn deflate_smaller(mut raw: impl Read, max_len: usize, total: &AtomicU64) -> Option<Vec<u8>> {
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::best());
    let mut chunk = vec![0u8; 64 * 1024];
    let mut stream_total = 0u64;
    loop {
        let n = raw.read(&mut chunk).ok()?;
        if n == 0 {
            break;
        }
        stream_total += n as u64;
        if stream_total > MAX_DEFLATE_STREAM_BYTES
            || total.fetch_add(n as u64, Ordering::Relaxed) > MAX_DEFLATE_TOTAL_BYTES
        {
            return None;
        }
        encoder.write_all(&chunk[..n]).ok()?;
        if encoder.get_ref().len() >= max_len {
            return None;
        }
    }
    encoder.finish().ok().filter(|out| out.len() < max_len)
}

/// Re-deflate a non-image stream at level 9 (or deflate it if raw).
/// Returns bytes saved.
fn deflate_best(stream: &mut Stream, total: &AtomicU64) -> i64 {
    let dict = &stream.dict;
    if matches!(dict.get(b"Subtype").and_then(Object::as_name), Ok(b"Image"))
        || matches!(dict.get(b"Type").and_then(Object::as_name), Ok(b"XRef" | b"ObjStm"))
    {
        return 0;
    }
    let old_len = stream.content.len();
    let out = match dict.get(b"Filter") {
        Err(_) if stream.allows_compression => deflate_smaller(stream.content.as_slice(), old_len, total),
        Ok(Object::Name(n)) if n == b"FlateDecode" && !dict.has(b"DecodeParms") => {
            deflate_smaller(ZlibDecoder::new(stream.content.as_slice()), old_len, total)
        }
        _ => None,
    };
    let Some(out) = out else { return 0 };
    let saved = old_len as i64 - out.len() as i64;
    stream.dict.set("Filter", Object::Name(b"FlateDecode".to_vec()));
    stream.set_content(out);
    saved
}

fn recompress_streams(doc: &mut Document) -> i64 {
    let total = AtomicU64::new(0);
    doc.objects
        .par_iter_mut()
        .map(|(_, obj)| match obj {
            Object::Stream(stream) => deflate_best(stream, &total),
            _ => 0,
        })
        .sum()
}

// ---------------------------------------------------------------- entry point

#[derive(Debug)]
pub enum Error {
    /// Encrypted input, and the password is missing or wrong.
    Encrypted,
    /// A page was asked for that the document, with this many pages, lacks.
    Pages(usize),
    /// lopdf could not read or write the document, or it is damaged or too
    /// complex to process safely.
    Pdf(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Encrypted => write!(f, "encrypted PDF: the password is missing or wrong"),
            Error::Pages(count) => write!(f, "{count}"),
            Error::Pdf(message) => write!(f, "{message}"),
        }
    }
}

/// Refuse a file that lopdf could only read in part. Loading skips objects it
/// cannot parse, and writing the rest would silently lose content.
///
/// lopdf rebuilds an unreadable cross-reference table by looking for objects.
/// That is fine as long as nothing is missing. Nothing lists the objects then,
/// so every reference has to lead somewhere and every page has to be there.
pub(crate) fn check_complete(doc: &Document) -> Result<(), Error> {
    fn missing(doc: &Document, obj: &Object, rebuilt: bool) -> Option<ObjectId> {
        match obj {
            Object::Reference(id) => {
                // A reference to an object the file never had is a legal null.
                let listed = match doc.reference_table.get(id.0) {
                    Some(XrefEntry::Normal { generation, .. }) => *generation == id.1,
                    Some(XrefEntry::Compressed { .. }) => id.1 == 0,
                    _ => false,
                };
                ((rebuilt || listed) && !doc.objects.contains_key(id)).then_some(*id)
            }
            Object::Array(items) => items.iter().find_map(|o| missing(doc, o, rebuilt)),
            Object::Dictionary(dict) => dict.iter().find_map(|(_, o)| missing(doc, o, rebuilt)),
            Object::Stream(stream) => stream.dict.iter().find_map(|(_, o)| missing(doc, o, rebuilt)),
            _ => None,
        }
    }
    let rebuilt = doc.xref_recovery == Some(XrefRecovery::Reconstructed);
    // The trailer of a rebuilt file may come from an older revision.
    let roots = doc.trailer.iter().filter(|(key, _)| !rebuilt || key.as_slice() == b"Root").map(|(_, o)| o);
    let lost = doc.objects.values().chain(roots).find_map(|o| missing(doc, o, rebuilt));
    if let Some((id, generation)) = lost {
        return Err(Error::Pdf(format!("damaged: object {id} {generation} is unreadable")));
    }
    if rebuilt {
        let declared = doc
            .catalog()
            .ok()
            .and_then(|catalog| deref(doc, catalog.get(b"Pages").ok()?).as_dict().ok())
            .and_then(|pages| int(doc, pages, b"Count"));
        let found = doc.get_pages().len();
        if found == 0 || declared != i64::try_from(found).ok() {
            return Err(Error::Pdf("damaged: pages are missing".into()));
        }
    }
    Ok(())
}

/// Names of the fonts that `wanted` picks.
fn fonts(doc: &Document, wanted: impl Fn(&Dictionary) -> bool) -> HashSet<Vec<u8>> {
    doc.objects
        .values()
        .filter_map(|obj| obj.as_dict().ok())
        .filter(|dict| name(doc, dict, b"Type") == Some(b"Font") && wanted(dict))
        .map(|dict| name(doc, dict, b"BaseFont").unwrap_or_default().to_vec())
        .collect()
}

fn is_descendant_font(doc: &Document, font: &Dictionary) -> bool {
    matches!(name(doc, font, b"Subtype"), Some(b"CIDFontType0" | b"CIDFontType2"))
}

pub struct Analysis {
    pub pages: usize,
    /// Images, not counting the masks of other images.
    pub images: usize,
    pub fonts: usize,
    pub max_image_dpi: Option<f32>,
}

/// What a PDF is made of.
pub fn analyze(input: &[u8], password: Option<&str>) -> Result<Analysis, Error> {
    let doc = document::open(input, password)?;
    let (placed, _) = image_placements(&doc)?;
    let images: HashMap<ObjectId, &Stream> = doc
        .objects
        .iter()
        .filter_map(|(id, obj)| Some((*id, obj.as_stream().ok()?)))
        .filter(|(_, stream)| is_image(&doc, stream))
        .collect();
    let masks: HashSet<ObjectId> = images
        .values()
        .flat_map(|stream| [&b"SMask"[..], b"Mask"].map(|key| stream.dict.get(key).and_then(Object::as_reference)))
        .flatten()
        .collect();
    let dpi = images.iter().filter(|(id, _)| !masks.contains(id)).filter_map(|(id, stream)| {
        let (w, h) = placed.get(id).filter(|(w, h)| *w > 0.0 && *h > 0.0)?;
        let (width, height) = (int(&doc, &stream.dict, b"Width")?, int(&doc, &stream.dict, b"Height")?);
        Some((width as f32 / w).max(height as f32 / h))
    });
    Ok(Analysis {
        pages: doc.get_pages().len(),
        images: images.keys().filter(|id| !masks.contains(id)).count(),
        fonts: fonts(&doc, |font| !is_descendant_font(&doc, font)).len(),
        max_image_dpi: dpi.reduce(f32::max),
    })
}

/// Compress PDFs held in memory, joined in order when there are several.
/// Returns the new file and stats.
pub fn compress(inputs: &[&[u8]], opts: &Options) -> Result<(Vec<u8>, Stats), Error> {
    let password = opts.password.as_deref();
    let docs = inputs.iter().map(|input| document::open(input, password)).collect::<Result<Vec<_>, _>>()?;
    let permissions = docs.iter().find_map(|doc| doc.encryption_state.as_ref()).map(|state| state.permissions());
    let mut doc = document::merge(docs)?;
    if let Some(pages) = &opts.pages {
        document::select_pages(&mut doc, pages)?;
        doc.prune_objects();
    }
    let mut stats = Stats { byte_deduped: dedupe_bytes(&mut doc), ..Stats::default() };
    if opts.images {
        process_images(&mut doc, opts, &mut stats)?;
    }
    document::set_metadata(&mut doc, &opts.metadata);
    doc.delete_zero_length_streams();
    doc.prune_objects();
    stats.flate_saved = recompress_streams(&mut doc);

    let modern = document::set_version(&mut doc, opts.version)?;
    if let (true, Some(password)) = (opts.keep_password, password) {
        document::protect(&mut doc, password, permissions, opts.version)?;
    }
    let mut save_options = SaveOptions::builder().use_object_streams(modern).use_xref_streams(modern).build();
    save_options.object_stream_config.compression_level = 9;
    save_options.object_stream_config.max_objects_per_stream = 200;
    let mut out = Vec::with_capacity(inputs.iter().map(|input| input.len()).sum::<usize>() / 4);
    doc.save_with_options(&mut out, save_options)
        .map_err(|e| Error::Pdf(format!("save: {e}")))?;
    Ok((out, stats))
}
