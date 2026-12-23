//! Regression tests for the engine, on small PDFs built in memory.

use std::io::Read;
use std::sync::atomic::AtomicU64;
use std::time::Instant;

use lopdf::{dictionary, xref::XrefType, Dictionary, Document, Object, ObjectId, Stream};

use crate::{
    bilevel::{downsample, Bitmap},
    document::Metadata,
    engine::{analyze, compress, decode_cmyk_jpeg, deflate_smaller, Error, Options},
    jbig2,
};

fn options() -> Options {
    Options { dpi: Some(100.0), quality: 60, mem_budget: 256 * 1024 * 1024, images: true, ..Options::default() }
}

/// One page of `inches` x `inches` that runs `content` with `xobjects`.
fn page_pdf(doc: &mut Document, inches: i64, content: &str, resources: Dictionary, extra: Dictionary) {
    let content_id = doc.add_object(Stream::new(dictionary! {}, content.as_bytes().to_vec()));
    let pages_id = doc.new_object_id();
    let mut page = dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), (inches * 72).into(), (inches * 72).into()],
        "Contents" => content_id,
        "Resources" => resources,
    };
    page.extend(&extra);
    let page_id = doc.add_object(page);
    doc.objects.insert(
        pages_id,
        dictionary! { "Type" => "Pages", "Kids" => vec![page_id.into()], "Count" => 1 }.into(),
    );
    let catalog = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
    doc.trailer.set("Root", catalog);
}

fn save(mut doc: Document) -> Vec<u8> {
    let mut out = Vec::new();
    doc.save_to(&mut out).unwrap();
    out
}

fn run(doc: Document) -> Document {
    let (out, _) = compress(&[&save(doc)], &options()).unwrap();
    Document::load_mem(&out).unwrap()
}

/// Noise over a gradient, so it looks like a photo.
fn photo(w: u32, h: u32, channels: u32) -> Vec<u8> {
    let mut seed = 1u32;
    let mut out = Vec::with_capacity((w * h * channels) as usize);
    for y in 0..h {
        for x in 0..w {
            for c in 0..channels {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                out.push(((x + y + c * 40) / 8 % 200) as u8 + (seed >> 28) as u8);
            }
        }
    }
    out
}

/// Black bars on white: hard edges only.
fn bars(w: u32, h: u32, channels: u32) -> Vec<u8> {
    (0..h).flat_map(|_| (0..w).flat_map(|x| vec![if x % 16 == 0 { 0 } else { 255 }; channels as usize])).collect()
}

fn image(w: u32, h: u32, space: &str, pixels: Vec<u8>, extra: Dictionary) -> Stream {
    let mut dict = dictionary! {
        "Type" => "XObject", "Subtype" => "Image",
        "Width" => i64::from(w), "Height" => i64::from(h),
        "ColorSpace" => space, "BitsPerComponent" => 8,
    };
    dict.extend(&extra);
    Stream::new(dict, pixels)
}

fn xobjects(items: &[(&str, ObjectId)]) -> Dictionary {
    let mut dict = Dictionary::new();
    items.iter().for_each(|(key, id)| dict.set(*key, *id));
    dictionary! { "XObject" => dict }
}

fn images(doc: &Document) -> Vec<&Stream> {
    doc.objects
        .values()
        .filter_map(|o| o.as_stream().ok())
        .filter(|s| s.dict.get(b"Subtype").and_then(Object::as_name).ok() == Some(b"Image"))
        .collect()
}

fn width(stream: &Stream) -> i64 {
    stream.dict.get(b"Width").unwrap().as_i64().unwrap()
}

fn filter(stream: &Stream) -> Option<&[u8]> {
    stream.dict.get(b"Filter").and_then(Object::as_name).ok()
}

fn mask_of(doc: &Document) -> &Stream {
    let owner = images(doc).into_iter().find(|s| s.dict.has(b"SMask")).unwrap();
    let id = owner.dict.get(b"SMask").unwrap().as_reference().unwrap();
    doc.get_object(id).unwrap().as_stream().unwrap()
}

#[test]
fn palettes_that_differ_only_in_non_utf8_bytes_stay_apart() {
    let mut doc = Document::with_version("1.5");
    let mut add = |palette: &[u8]| {
        let mut stream = image(8, 8, "DeviceGray", vec![1; 64], dictionary! {});
        let lookup = Object::string_literal(palette.to_vec());
        stream.dict.set("ColorSpace", vec!["Indexed".into(), "DeviceRGB".into(), 1.into(), lookup]);
        doc.add_object(stream)
    };
    let (a, b, same_as_b) = (add(b"\xff\0\0\0\xff\0"), add(b"\xfe\0\0\0\xfe\0"), add(b"\xfe\0\0\0\xfe\0"));
    page_pdf(&mut doc, 8, "/A Do /B Do /C Do", xobjects(&[("A", a), ("B", b), ("C", same_as_b)]), dictionary! {});
    assert_eq!(images(&run(doc)).len(), 2);
}

#[test]
fn color_key_images_keep_their_exact_pixels() {
    let mut doc = Document::with_version("1.5");
    let key: Vec<Object> = vec![250.into(); 6];
    let pixels = photo(600, 600, 3);
    let id = doc.add_object(image(600, 600, "DeviceRGB", pixels.clone(), dictionary! { "Mask" => key }));
    page_pdf(&mut doc, 8, "72 0 0 72 0 0 cm /A Do", xobjects(&[("A", id)]), dictionary! {});
    let out = run(doc);
    assert_eq!(images(&out)[0].get_plain_content().unwrap(), pixels);
}

#[test]
fn photos_become_smaller_jpegs() {
    let mut doc = Document::with_version("1.5");
    let id = doc.add_object(image(600, 600, "DeviceRGB", photo(600, 600, 3), dictionary! {}));
    page_pdf(&mut doc, 8, "72 0 0 72 0 0 cm /A Do", xobjects(&[("A", id)]), dictionary! {});
    let out = run(doc);
    assert_eq!((width(images(&out)[0]), filter(images(&out)[0])), (100, Some(&b"DCTDecode"[..])));
}

#[test]
fn flat_art_stays_lossless() {
    let mut doc = Document::with_version("1.5");
    let pixels = bars(300, 300, 3);
    let id = doc.add_object(image(300, 300, "DeviceRGB", pixels.clone(), dictionary! {}));
    page_pdf(&mut doc, 8, "216 0 0 216 0 0 cm /A Do", xobjects(&[("A", id)]), dictionary! {});
    let out = run(doc);
    assert_eq!(filter(images(&out)[0]), Some(&b"FlateDecode"[..]));
    assert_eq!(images(&out)[0].get_plain_content().unwrap(), pixels);
}

#[test]
fn soft_masks_are_lossless_and_follow_the_size_of_their_image() {
    // 40 inches wide: at 100 dpi neither needs downsampling.
    let mut doc = Document::with_version("1.5");
    let alpha = photo(3000, 300, 1);
    let mask = doc.add_object(image(3000, 300, "DeviceGray", alpha.clone(), dictionary! {}));
    let id = doc.add_object(image(3000, 300, "DeviceRGB", photo(3000, 300, 3), dictionary! { "SMask" => mask }));
    page_pdf(&mut doc, 40, "2880 0 0 288 0 0 cm /A Do", xobjects(&[("A", id)]), dictionary! {});
    let out = run(doc);
    assert_eq!(mask_of(&out).get_plain_content().unwrap(), alpha);
}

#[test]
fn matte_pairs_keep_the_same_pixel_size() {
    let mut doc = Document::with_version("1.5");
    let matte: Vec<Object> = vec![0.into(); 3];
    let mask = doc.add_object(image(900, 900, "DeviceGray", photo(900, 900, 1), dictionary! { "Matte" => matte }));
    let id = doc.add_object(image(900, 900, "DeviceRGB", photo(900, 900, 3), dictionary! { "SMask" => mask }));
    page_pdf(&mut doc, 8, "72 0 0 72 0 0 cm /A Do", xobjects(&[("A", id)]), dictionary! {});
    assert!(images(&run(doc)).into_iter().all(|s| width(s) == 900));
}

#[test]
fn user_unit_scales_the_drawn_size() {
    let mut doc = Document::with_version("1.6");
    let id = doc.add_object(image(1000, 1000, "DeviceRGB", photo(1000, 1000, 3), dictionary! {}));
    // 1 inch times 10.
    let unit = dictionary! { "UserUnit" => 10 };
    page_pdf(&mut doc, 8, "72 0 0 72 0 0 cm /A Do", xobjects(&[("A", id)]), unit);
    assert_eq!(width(images(&run(doc))[0]), 1000);
}

#[test]
fn an_image_also_used_by_a_pattern_keeps_its_resolution() {
    let mut doc = Document::with_version("1.5");
    let id = doc.add_object(image(2000, 200, "DeviceRGB", photo(2000, 200, 3), dictionary! {}));
    let pattern = doc.add_object(Stream::new(
        dictionary! { "Type" => "Pattern", "PatternType" => 1, "Resources" => xobjects(&[("A", id)]) },
        b"1440 0 0 144 0 0 cm /A Do".to_vec(),
    ));
    let mut resources = xobjects(&[("A", id)]);
    resources.set("Pattern", dictionary! { "P" => pattern });
    page_pdf(&mut doc, 20, "72 0 0 7 0 0 cm /A Do", resources, dictionary! {});
    assert_eq!(width(images(&run(doc))[0]), 2000);
}

#[test]
fn jpegs_stored_as_plain_rgb_are_left_alone() {
    let mut jpeg = Vec::new();
    jpeg_encoder::Encoder::new(&mut jpeg, 95)
        .encode(&photo(600, 600, 3), 600, 600, jpeg_encoder::ColorType::Rgb)
        .unwrap();
    let mut doc = Document::with_version("1.5");
    let extra = dictionary! { "Filter" => "DCTDecode", "DecodeParms" => dictionary! { "ColorTransform" => 0 } };
    let id = doc.add_object(image(600, 600, "DeviceRGB", jpeg.clone(), extra));
    page_pdf(&mut doc, 8, "72 0 0 72 0 0 cm /A Do", xobjects(&[("A", id)]), dictionary! {});
    let out = run(doc);
    assert_eq!(images(&out)[0].content, jpeg);
    assert!(images(&out)[0].dict.has(b"DecodeParms"));
}

fn form(resources: Dictionary, content: String) -> Stream {
    Stream::new(
        dictionary! { "Type" => "XObject", "Subtype" => "Form", "Resources" => resources },
        content.into_bytes(),
    )
}

#[test]
fn a_form_that_draws_itself_ends() {
    let mut doc = Document::with_version("1.5");
    let id = doc.new_object_id();
    doc.objects.insert(id, form(xobjects(&[("F", id)]), "/F Do ".repeat(100)).into());
    page_pdf(&mut doc, 8, "/F Do", xobjects(&[("F", id)]), dictionary! {});
    let started = Instant::now();
    run(doc);
    assert!(started.elapsed().as_secs() < 5);
}

#[test]
fn nested_forms_that_multiply_are_refused() {
    let mut doc = Document::with_version("1.5");
    let mut id = doc.add_object(form(dictionary! {}, "0 g".into()));
    for _ in 0..7 {
        id = doc.add_object(form(xobjects(&[("F", id)]), "/F Do ".repeat(100)));
    }
    page_pdf(&mut doc, 8, "/F Do", xobjects(&[("F", id)]), dictionary! {});
    let error = compress(&[&save(doc)], &options()).unwrap_err();
    assert!(matches!(&error, Error::Pdf(m) if m.contains("too complex")), "{error}");
}

#[test]
fn an_endless_stream_is_not_deflated() {
    let total = AtomicU64::new(0);
    assert!(deflate_smaller(std::io::repeat(0).take(u64::MAX), usize::MAX, &total).is_none());
}

#[test]
fn a_file_with_an_unreadable_object_is_refused() {
    let mut doc = Document::with_version("1.4");
    page_pdf(&mut doc, 8, "0 0 72 72 re f", dictionary! {}, dictionary! {});
    let mut bytes = save(doc);
    assert!(compress(&[&bytes], &options()).is_ok());
    // Object 1 is the page content: break its header, the table still lists it.
    let at = bytes.windows(7).position(|w| w == b"1 0 obj").unwrap();
    bytes[at..at + 7].copy_from_slice(b"x x xxx");
    let error = compress(&[&bytes], &options()).unwrap_err();
    assert!(matches!(&error, Error::Pdf(m) if m.contains("damaged")), "{error}");
}

/// Three pages with an image each, in both ways to write an index.
fn healthy_files() -> Vec<Vec<u8>> {
    let input = numbered(3, |_, _, _| {});
    [Some(1.4), Some(1.7)]
        .map(|version| compress(&[&input], &Options { version, ..options() }).unwrap().0)
        .into_iter()
        .collect()
}

fn find(bytes: &[u8], text: &str) -> usize {
    bytes.windows(text.len()).rposition(|w| w == text.as_bytes()).unwrap()
}

#[test]
fn a_broken_index_is_rebuilt_when_nothing_is_lost() {
    for file in healthy_files() {
        let tail = find(&file, "startxref");
        let bad_pointer = [&file[..tail], b"startxref\n12\n%%EOF"].concat();
        let no_tail = file[..tail].to_vec();
        let shifted = [&file[..16], b"\n\n\n", &file[16..]].concat();
        for damaged in [bad_pointer, no_tail, shifted] {
            let (out, _) = compress(&[&damaged], &options()).unwrap();
            assert_eq!(texts(&load(&out)), texts(&load(&file)));
        }
    }
}

#[test]
fn a_file_that_lost_objects_is_refused_at_any_length() {
    for file in healthy_files() {
        let whole = texts(&load(&file));
        for cut in (100..find(&file, "startxref")).step_by(37) {
            // Refused, or else complete.
            if let Ok((out, _)) = compress(&[&file[..cut]], &options()) {
                assert_eq!(texts(&load(&out)), whole, "cut at {cut} of {}", file.len());
            }
        }
    }
}

#[test]
fn a_wrong_offset_in_the_index_is_repaired() {
    let mut doc = Document::with_version("1.4");
    page_pdf(&mut doc, 8, "0 0 72 72 re f", dictionary! {}, dictionary! {});
    doc.reference_table.cross_reference_type = XrefType::CrossReferenceTable;
    let mut bytes = save(doc);
    // Point the table entry of object 1 (the page content) at object 2.
    let (from, to) = (format!("{:010} 00000", find(&bytes, "1 0 obj")), format!("{:010} 00000", find(&bytes, "2 0 obj")));
    let entry = find(&bytes, &from);
    bytes[entry..entry + 16].copy_from_slice(to.as_bytes());
    let (out, _) = compress(&[&bytes], &options()).unwrap();
    assert_eq!(texts(&load(&out)), ["0 0 72 72 re f"]);
}

/// Smooth inks, each with its own direction, so a swap or an inversion shows.
fn inks(w: u32, h: u32) -> Vec<u8> {
    (0..h).flat_map(|y| (0..w).flat_map(move |x| [x * 200 / w, y * 200 / h, 40, (x + y) * 90 / (w + h)])).map(|v| v as u8).collect()
}

fn mean_difference(a: &[u8], b: &[u8]) -> f64 {
    assert_eq!(a.len(), b.len());
    a.iter().zip(b).map(|(a, b)| f64::from(a.abs_diff(*b))).sum::<f64>() / a.len() as f64
}

#[test]
fn cmyk_images_become_smaller_and_keep_their_inks() {
    let expected = inks(100, 100);
    let light: Vec<u8> = inks(600, 600).iter().map(|v| 255 - v).collect();
    let jpeg = |kind| {
        let mut out = Vec::new();
        jpeg_encoder::Encoder::new(&mut out, 98).encode(&light, 600, 600, kind).unwrap();
        out
    };
    // Both layouts, at sizes that do and do not fill the last block.
    for kind in [jpeg_encoder::ColorType::Cmyk, jpeg_encoder::ColorType::CmykAsYcck] {
        for (size, factor) in [(200, jpeg_encoder::SamplingFactor::R_4_2_0), (201, jpeg_encoder::SamplingFactor::R_4_4_4)] {
            let light: Vec<u8> = inks(size, size).iter().map(|v| 255 - v).collect();
            let mut out = Vec::new();
            let mut encoder = jpeg_encoder::Encoder::new(&mut out, 90);
            encoder.set_sampling_factor(factor);
            encoder.encode(&light, size as u16, size as u16, kind).unwrap();
            let pixels = decode_cmyk_jpeg(&out, size, size).unwrap();
            assert!(mean_difference(&pixels, &inks(size, size)) < 2.0);
        }
    }
    let dct = || dictionary! { "Filter" => "DCTDecode" };
    let inverted: Vec<Object> = [1, 0].repeat(4).into_iter().map(Object::from).collect();
    let mut with_decode = dct();
    with_decode.set("Decode", inverted.clone());
    for (pixels, extra) in [
        (inks(600, 600), dictionary! {}),
        (jpeg(jpeg_encoder::ColorType::Cmyk), dct()),
        (jpeg(jpeg_encoder::ColorType::CmykAsYcck), dct()),
        (jpeg(jpeg_encoder::ColorType::CmykAsYcck), with_decode),
    ] {
        let has_decode = extra.has(b"Decode");
        let mut doc = Document::with_version("1.5");
        let id = doc.add_object(image(600, 600, "DeviceCMYK", pixels, extra));
        page_pdf(&mut doc, 8, "72 0 0 72 0 0 cm /A Do", xobjects(&[("A", id)]), dictionary! {});
        let out = run(doc);
        let result = images(&out)[0];
        assert_eq!((width(result), filter(result)), (100, Some(&b"DCTDecode"[..])));
        assert_eq!(result.dict.get(b"ColorSpace").unwrap().as_name().unwrap(), b"DeviceCMYK");
        assert_eq!(result.dict.has(b"Decode"), has_decode);
        let pixels = decode_cmyk_jpeg(&result.content, 100, 100).unwrap();
        assert!(mean_difference(&pixels, &expected) < 3.0, "{has_decode} {:?} {:?}", &pixels[20000..20008], &expected[20000..20008]);
    }
}

fn indexed(pixels: Vec<u8>, colors: Vec<u8>) -> Document {
    let mut doc = Document::with_version("1.5");
    let mut stream = image(600, 600, "DeviceGray", pixels, dictionary! {});
    let lookup = doc.add_object(Stream::new(dictionary! {}, colors));
    stream.dict.set("ColorSpace", vec!["Indexed".into(), "DeviceRGB".into(), 255.into(), lookup.into()]);
    let id = doc.add_object(stream);
    page_pdf(&mut doc, 8, "72 0 0 72 0 0 cm /A Do", xobjects(&[("A", id)]), dictionary! {});
    doc
}

#[test]
fn images_with_a_palette_become_smaller() {
    let colors: Vec<u8> = (0..=255u8).flat_map(|i| [i, 255 - i, i / 2]).collect();
    let out = run(indexed(photo(600, 600, 1), colors.clone()));
    let result = images(&out)[0];
    assert_eq!((width(result), filter(result)), (100, Some(&b"DCTDecode"[..])));
    assert_eq!(result.dict.get(b"ColorSpace").unwrap().as_name().unwrap(), b"DeviceRGB");

    // Drawn sharp: same pixels, same palette.
    let opts = Options { dpi: None, ..options() };
    let bars = bars(600, 600, 1);
    let (out, _) = compress(&[&save(indexed(bars.clone(), colors))], &opts).unwrap();
    let out = load(&out);
    let result = images(&out).into_iter().find(|s| s.get_plain_content().unwrap() == bars).unwrap();
    assert!(result.dict.get(b"ColorSpace").unwrap().as_array().is_ok());
}

#[test]
fn an_index_past_its_palette_leaves_the_image_alone() {
    let pixels = photo(600, 600, 1);
    let out = run(indexed(pixels.clone(), vec![0; 30]));
    assert_eq!(images(&out)[0].get_plain_content().unwrap(), pixels);
}

#[test]
fn a_panic_becomes_an_error_even_from_a_worker_thread() {
    use rayon::prelude::*;
    let error = crate::guarded(|| {
        (0..8).into_par_iter().for_each(|i| assert!(i != 5, "boom"));
        Ok(())
    });
    assert!(matches!(error, Err(Error::Pdf(_))));
}

// ---------------------------------------------------------------- 1-bit images

/// Text-like strokes, 0 = black. `w` need not fill the last byte.
fn strokes(w: u32, h: u32) -> Vec<u8> {
    let stride = w.div_ceil(8) as usize;
    let mut bits = vec![0xFF; stride * h as usize];
    for y in 0..h {
        for x in (0..w).filter(|x| y % 40 < 24 && (x + y / 3) % 37 < 4) {
            bits[y as usize * stride + x as usize / 8] &= !(0x80 >> (x % 8));
        }
    }
    bits
}

fn jbig2_samples(data: &[u8], w: u32, h: u32) -> Vec<u8> {
    let settings = hayro_jbig2::DecodeSettings { strict: true, ..Default::default() };
    let page = hayro_jbig2::Page::new_embedded(data, None, &settings).unwrap();
    assert_eq!((page.width(), page.height()), (w, h));
    page.decode().unwrap().data_u8().unwrap().into_iter().map(|v| u8::from(v != 0)).collect()
}

fn samples(image: &Bitmap) -> Vec<u8> {
    let mut row = vec![0; image.width as usize];
    (0..image.height as usize)
        .flat_map(|y| {
            image.unpack_row(y, &mut row);
            row.clone()
        })
        .collect()
}

#[test]
fn jbig2_is_lossless_for_any_width_and_content() {
    let mut seed = 7u32;
    let mut noise = |len: usize| -> Vec<u8> {
        (0..len)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (seed >> 24) as u8
            })
            .collect()
    };
    for (w, h) in [(1u32, 1u32), (2, 5), (7, 9), (8, 8), (65, 40), (301, 203)] {
        let len = w.div_ceil(8) as usize * h as usize;
        for bits in [strokes(w, h), noise(len), vec![0; len], vec![0xFF; len]] {
            let image = Bitmap::new(w, h, bits).unwrap();
            assert_eq!(jbig2_samples(&jbig2::encode(&image), w, h), samples(&image), "{w}x{h}");
        }
    }
}

#[test]
fn thin_strokes_survive_downsampling() {
    // One black column every 10 pixels, 1.5 pixels of source per output pixel.
    for ink in [0u8, 1] {
        let (w, h) = (300u32, 30u32);
        let stride = w.div_ceil(8) as usize;
        let mut bits = vec![if ink == 0 { 0xFF } else { 0 }; stride * h as usize];
        for y in 0..h as usize {
            (0..w as usize).step_by(10).for_each(|x| bits[y * stride + x / 8] ^= 0x80 >> (x % 8));
        }
        let small = downsample(&Bitmap::new(w, h, bits).unwrap(), 240, 24, ink);
        let inked = samples(&small)[..240].iter().filter(|s| **s == ink).count();
        assert!(inked >= 30, "{inked} of 30 strokes left with ink {ink}");
    }
}

fn one_bit(w: u32, h: u32, extra: Dictionary) -> Stream {
    let mut stream = image(w, h, "DeviceGray", strokes(w, h), extra);
    stream.dict.set("BitsPerComponent", 1);
    stream
}

#[test]
fn scans_become_smaller_jbig2_at_twice_the_dpi() {
    let mut doc = Document::with_version("1.4");
    let id = doc.add_object(one_bit(2400, 3000, dictionary! {}));
    page_pdf(&mut doc, 10, "576 0 0 720 0 0 cm /A Do", xobjects(&[("A", id)]), dictionary! {});
    let out = run(doc);
    let small = images(&out)[0];
    assert_eq!((width(small), filter(small)), (1600, Some(&b"JBIG2Decode"[..])));
}

#[test]
fn stencil_masks_keep_their_decode_array_and_pixels() {
    let mut doc = Document::with_version("1.4");
    let decode: Vec<Object> = vec![1.into(), 0.into()];
    let mut stream = one_bit(801, 1000, dictionary! { "ImageMask" => true, "Decode" => decode });
    stream.dict.remove(b"ColorSpace");
    let expected = samples(&Bitmap::new(801, 1000, stream.content.clone()).unwrap());
    let id = doc.add_object(stream);
    page_pdf(&mut doc, 10, "576 0 0 720 0 0 cm /A Do", xobjects(&[("A", id)]), dictionary! {});
    let out = run(doc);
    let mask = images(&out)[0];
    assert_eq!(filter(mask), Some(&b"JBIG2Decode"[..]));
    assert!(mask.dict.has(b"Decode") && mask.dict.has(b"ImageMask"));
    assert_eq!(jbig2_samples(&mask.content, 801, 1000), expected);
}

// ---------------------------------------------------------------- document

/// `count` pages that say "p1", "p2"...
fn numbered(count: usize, extra: impl Fn(&mut Document, &[ObjectId], &mut Dictionary)) -> Vec<u8> {
    let mut doc = Document::with_version("1.4");
    let pages_id = doc.new_object_id();
    let ids: Vec<ObjectId> = (1..=count)
        .map(|n| {
            let content = doc.add_object(Stream::new(dictionary! {}, format!("(p{n}) Tj").into_bytes()));
            doc.add_object(dictionary! { "Type" => "Page", "Parent" => pages_id, "Contents" => content })
        })
        .collect();
    let kids: Vec<Object> = ids.iter().map(|id| (*id).into()).collect();
    let media: Vec<Object> = vec![0.into(), 0.into(), (100 + count as i64).into(), 100.into()];
    let node = dictionary! {
        "Type" => "Pages", "Kids" => kids, "Count" => count as i64, "MediaBox" => media, "Rotate" => 90,
    };
    doc.objects.insert(pages_id, node.into());
    let mut catalog = dictionary! { "Type" => "Catalog", "Pages" => pages_id };
    extra(&mut doc, &ids, &mut catalog);
    let catalog = doc.add_object(catalog);
    doc.trailer.set("Root", catalog);
    save(doc)
}

fn texts(doc: &Document) -> Vec<String> {
    doc.page_iter().map(|id| String::from_utf8(doc.get_page_content(id)).unwrap().trim().to_owned()).collect()
}

fn load(bytes: &[u8]) -> Document {
    Document::load_mem(bytes).unwrap()
}

fn contains(bytes: &[u8], text: &str) -> bool {
    let doc = load(bytes);
    doc.objects.values().any(|o| format!("{o:?}").contains(text))
}

#[test]
fn pages_are_picked_in_order_and_may_repeat() {
    let input = numbered(5, |_, _, _| {});
    let pages = Some(vec![5, 1, 1, 3]);
    let (out, _) = compress(&[&input], &Options { pages, ..options() }).unwrap();
    let doc = load(&out);
    assert_eq!(texts(&doc), ["(p5) Tj", "(p1) Tj", "(p1) Tj", "(p3) Tj"]);
    for id in doc.page_iter() {
        let page = doc.get_dictionary(id).unwrap();
        assert_eq!(page.get(b"Rotate").unwrap().as_i64().unwrap(), 90);
        assert!(page.has(b"MediaBox"));
    }
    let error = compress(&[&input], &Options { pages: Some(vec![6]), ..options() }).unwrap_err();
    assert!(matches!(error, Error::Pages(5)));
}

#[test]
fn nothing_of_a_dropped_page_stays() {
    let input = numbered(2, |doc, pages, catalog| {
        let mut fields: Vec<Object> = Vec::new();
        for (n, page) in pages.iter().enumerate() {
            let field = doc.add_object(dictionary! {
                "Subtype" => "Widget", "FT" => "Tx", "P" => *page,
                "T" => Object::string_literal(format!("field{n}")),
                "V" => Object::string_literal(format!("secret{n}")),
            });
            doc.get_dictionary_mut(*page).unwrap().set("Annots", vec![field.into()]);
            fields.push(field.into());
        }
        catalog.set("AcroForm", dictionary! { "Fields" => fields });
        let tag = doc.add_object(dictionary! { "Pg" => pages[1], "ActualText" => Object::string_literal("tagsecret") });
        catalog.set("StructTreeRoot", dictionary! { "K" => tag });
        let item = doc.add_object(dictionary! {
            "Title" => Object::string_literal("booksecret"), "Dest" => vec![pages[1].into(), "Fit".into()],
        });
        catalog.set("Outlines", dictionary! { "First" => item, "Last" => item });
    });
    let (out, _) = compress(&[&input], &Options { pages: Some(vec![1]), ..options() }).unwrap();
    assert!(contains(&out, "secret0"));
    for gone in ["secret1", "field1", "tagsecret", "booksecret", "p2"] {
        assert!(!contains(&out, gone), "{gone} is still in the file");
    }
}

fn with_form_and_link(count: usize) -> Vec<u8> {
    numbered(count, |doc, pages, catalog| {
        let field = doc.add_object(dictionary! {
            "Subtype" => "Widget", "FT" => "Tx", "T" => Object::string_literal("name"), "P" => pages[0],
        });
        let link = doc.add_object(dictionary! { "Subtype" => "Link", "Dest" => Object::string_literal("end") });
        doc.get_dictionary_mut(pages[0]).unwrap().set("Annots", vec![field.into(), link.into()]);
        catalog.set("AcroForm", dictionary! { "Fields" => vec![field.into()] });
        let last = *pages.last().unwrap();
        let target: Vec<Object> = vec![last.into(), "Fit".into()];
        let names: Vec<Object> = vec![Object::string_literal("end"), target.into()];
        catalog.set("Names", dictionary! { "Dests" => dictionary! { "Names" => names } });
        let item = doc.add_object(dictionary! { "Title" => Object::string_literal("start"), "Dest" => "end" });
        catalog.set("Outlines", dictionary! { "First" => item, "Last" => item, "Count" => 1 });
    })
}

#[test]
fn joined_files_keep_pages_links_fields_and_bookmarks_apart() {
    let (a, b) = (with_form_and_link(2), with_form_and_link(3));
    let (out, _) = compress(&[&a, &b], &options()).unwrap();
    let doc = load(&out);
    assert_eq!(texts(&doc), ["(p1) Tj", "(p2) Tj", "(p1) Tj", "(p2) Tj", "(p3) Tj"]);

    let pages: Vec<ObjectId> = doc.page_iter().collect();
    let target_of = |page: usize| {
        let link = doc.get_page_annotations(pages[page]).unwrap().into_iter().find(|d| d.has(b"Dest")).unwrap();
        link.get(b"Dest").unwrap().as_array().unwrap()[0].as_reference().unwrap()
    };
    assert_eq!((target_of(0), target_of(2)), (pages[1], pages[4]));

    let catalog = doc.catalog().unwrap();
    let form = doc.dereference(catalog.get(b"AcroForm").unwrap()).unwrap().1.as_dict().unwrap();
    let names: Vec<&[u8]> = doc.dereference(form.get(b"Fields").unwrap()).unwrap().1.as_array().unwrap()
        .iter()
        .map(|f| doc.get_dictionary(f.as_reference().unwrap()).unwrap().get(b"T").unwrap().as_str().unwrap())
        .collect();
    assert_eq!(names, [&b"name"[..], b"name_2"]);

    let outlines = doc.get_dictionary(catalog.get(b"Outlines").unwrap().as_reference().unwrap()).unwrap();
    let first = doc.get_dictionary(outlines.get(b"First").unwrap().as_reference().unwrap()).unwrap();
    assert_eq!(first.get(b"Next").unwrap(), outlines.get(b"Last").unwrap());
}

#[test]
fn a_hidden_layer_stays_hidden_after_joining() {
    let plain = numbered(1, |_, _, _| {});
    let layered = numbered(1, |doc, _, catalog| {
        let layer = doc.add_object(dictionary! { "Type" => "OCG", "Name" => Object::string_literal("draft") });
        let config = dictionary! { "OFF" => vec![layer.into()] };
        catalog.set("OCProperties", dictionary! { "OCGs" => vec![layer.into()], "D" => config });
    });
    let (out, _) = compress(&[&plain, &layered, &layered], &options()).unwrap();
    let doc = load(&out);
    let layers = doc.dereference(doc.catalog().unwrap().get(b"OCProperties").unwrap()).unwrap().1.as_dict().unwrap();
    let config = doc.dereference(layers.get(b"D").unwrap()).unwrap().1.as_dict().unwrap();
    assert_eq!(config.get(b"OFF").unwrap().as_array().unwrap().len(), 2);
}

#[test]
fn metadata_is_set_stripped_and_sanitized() {
    let input = numbered(1, |doc, pages, catalog| {
        let xmp = doc.add_object(Stream::new(dictionary! { "Type" => "Metadata" }, b"<x>old</x>".to_vec()));
        catalog.set("Metadata", xmp);
        doc.get_dictionary_mut(pages[0]).unwrap().set("Metadata", xmp);
        let text = Object::string_literal;
        let info = dictionary! {
            "Title" => text("old"), "Author" => text("ana"), "Creator" => text("app"), "Custom" => text("extra"),
        };
        let info = doc.add_object(info);
        doc.trailer.set("Info", info);
    });
    let info_of = |metadata: Metadata| {
        let (out, _) = compress(&[&input], &Options { metadata, ..options() }).unwrap();
        let doc = load(&out);
        let info = doc.trailer.get(b"Info").ok().map(|id| doc.get_dictionary(id.as_reference().unwrap()).unwrap().clone());
        let text = |key: &[u8]| {
            info.as_ref().and_then(|i| i.get(key).ok()).map(|o| lopdf::decode_text_string(o).unwrap())
        };
        let xmp = doc.objects.values().any(|o| o.as_stream().is_ok_and(|s| s.dict.has_type(b"Metadata")));
        (text(b"Title"), text(b"Author"), text(b"Creator"), text(b"Custom"), xmp)
    };
    let some = |s: &str| Some(s.to_owned());
    let title = some("Relat\u{f3}rio \u{1F600}");
    let set = Metadata { title: title.clone(), ..Metadata::default() };
    assert_eq!(info_of(Metadata::default()), (some("old"), some("ana"), some("app"), some("extra"), true));
    let (new, author, creator, custom, _) = info_of(set.clone());
    assert_eq!((new, author, creator, custom), (title.clone(), some("ana"), some("app"), some("extra")));
    let (new, author, creator, custom, _) = info_of(Metadata { strip: true, ..set });
    assert_eq!((new, author, creator, custom), (title, None, None, some("extra")));
    let sanitize = Metadata { sanitize: true, ..Metadata::default() };
    assert_eq!(info_of(sanitize), (None, None, None, None, false));
}

#[test]
fn the_version_is_honoured_or_refused() {
    let input = numbered(1, |_, _, _| {});
    let at = |input: &[u8], v: f32| compress(&[input], &Options { version: Some(v), ..options() }).map(|(out, _)| out);
    let old = at(&input, 1.4).unwrap();
    assert!(old.starts_with(b"%PDF-1.4"));
    assert!(!contains(&old, "ObjStm"));
    assert!(matches!(load(&old).reference_table.cross_reference_type, XrefType::CrossReferenceTable));
    assert!(at(&input, 1.7).unwrap().starts_with(b"%PDF-1.7"));
    let layered = numbered(1, |_, _, catalog| catalog.set("OCProperties", dictionary! {}));
    assert!(matches!(at(&layered, 1.4), Err(Error::Pdf(m)) if m.contains("needs PDF 1.5")));
}

#[test]
fn passwords_open_and_protect() {
    let input = numbered(2, |doc, _, _| {
        let info = doc.add_object(dictionary! { "Title" => Object::string_literal("inside") });
        doc.trailer.set("Info", info);
    });
    let password = Some("s\u{e9}cret".to_owned());
    for version in [None, Some(1.6)] {
        let keep = Options { password: password.clone(), keep_password: true, version, ..options() };
        let (locked, _) = compress(&[&input], &keep).unwrap();
        assert!(!locked.windows(6).any(|w| w == b"inside"));
        assert!(matches!(compress(&[&locked], &options()), Err(Error::Encrypted)));
        let wrong = Options { password: Some("no".into()), ..options() };
        assert!(matches!(compress(&[&locked], &wrong), Err(Error::Encrypted)));

        let remove = Options { password: password.clone(), ..options() };
        let (open, _) = compress(&[&locked], &remove).unwrap();
        assert_eq!(texts(&load(&open)), ["(p1) Tj", "(p2) Tj"]);
        assert!(contains(&open, "inside"));
        assert_eq!(analyze(&locked, password.as_deref()).unwrap().pages, 2);
    }
}

#[test]
fn analysis_counts_images_without_masks_and_measures_them() {
    let mut doc = Document::with_version("1.5");
    let mask = doc.add_object(image(300, 300, "DeviceGray", photo(300, 300, 1), dictionary! {}));
    let id = doc.add_object(image(300, 600, "DeviceRGB", photo(300, 600, 3), dictionary! { "SMask" => mask }));
    let font = doc.add_object(dictionary! { "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica" });
    let mut resources = xobjects(&[("A", id)]);
    resources.set("Font", dictionary! { "F" => font });
    page_pdf(&mut doc, 8, "72 0 0 72 0 0 cm /A Do", resources, dictionary! {});
    let input = save(doc);
    let found = analyze(&input, None).unwrap();
    assert_eq!((found.pages, found.images, found.fonts, found.max_image_dpi), (1, 1, 1, Some(600.0)));
}

fn locked() -> (Vec<u8>, Options) {
    let password = Some("pw".to_owned());
    let keep = Options { password: password.clone(), keep_password: true, version: Some(1.6), ..options() };
    let (bytes, _) = compress(&[&numbered(2, |_, _, _| {})], &keep).unwrap();
    (bytes, Options { password, ..options() })
}

#[test]
fn a_crypt_filter_with_the_wrong_type_is_still_decrypted() {
    // Rebuild the encryption dictionary with a /Type that is not /CryptFilter.
    let (bytes, open) = locked();
    let at = bytes.windows(6).position(|w| w == b"/StdCF").unwrap();
    let dict = at + bytes[at..].windows(2).position(|w| w == b"<<").unwrap() + 2;
    let mut wrong = bytes.clone();
    let entry = b"/Type/CryptFilter";
    match wrong[dict..dict + 60].windows(entry.len()).position(|w| w == entry) {
        Some(found) => {
            wrong.splice(dict + found..dict + found + entry.len(), *b"/Type/CryptAlgorithm");
        }
        None => {
            wrong.splice(dict..dict, *b"/Type/CryptAlgorithm");
        }
    }
    // The dictionary is the last object: only the table after it has moved.
    let shift = wrong.len() - bytes.len();
    let tail = wrong.windows(9).rposition(|w| w == b"startxref").unwrap() + 10;
    let table: usize = std::str::from_utf8(&wrong[tail..]).unwrap().lines().next().unwrap().trim().parse().unwrap();
    wrong.truncate(tail);
    wrong.extend_from_slice(format!("{}\n%%EOF", table + shift).as_bytes());
    let (out, _) = compress(&[&wrong], &open).unwrap();
    assert_eq!(texts(&load(&out)), ["(p1) Tj", "(p2) Tj"]);
}

#[test]
fn an_object_that_cannot_be_decrypted_is_refused() {
    let (mut bytes, open) = locked();
    let end = bytes.windows(9).position(|w| w == b"endstream").unwrap();
    // The last cipher block holds the padding.
    (end - 17..end - 1).for_each(|i| bytes[i] ^= 0x5A);
    let error = compress(&[&bytes], &open).unwrap_err();
    assert!(matches!(&error, Error::Pdf(m) if m.contains("decrypted")), "{error}");
}
