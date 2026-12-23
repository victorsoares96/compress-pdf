//! Regression tests for the engine, on small PDFs built in memory.

use std::io::Read;
use std::sync::atomic::AtomicU64;
use std::time::Instant;

use lopdf::{dictionary, xref::XrefType, Dictionary, Document, Object, ObjectId, Stream};

use crate::engine::{compress, deflate_smaller, Error, Options};

const OPTIONS: Options = Options { dpi: 100.0, quality: 60, mem_budget: 256 * 1024 * 1024, images: true };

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
    let (out, _) = compress(&save(doc), &OPTIONS).unwrap();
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
    let error = compress(&save(doc), &OPTIONS).unwrap_err();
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
    assert!(compress(&bytes, &OPTIONS).is_ok());
    // Object 1 is the page content: break its header, the table still lists it.
    let at = bytes.windows(7).position(|w| w == b"1 0 obj").unwrap();
    bytes[at..at + 7].copy_from_slice(b"x x xxx");
    let error = compress(&bytes, &OPTIONS).unwrap_err();
    assert!(matches!(&error, Error::Pdf(m) if m.contains("damaged")), "{error}");
}

#[test]
fn a_file_with_a_wrong_offset_is_refused() {
    let mut doc = Document::with_version("1.4");
    page_pdf(&mut doc, 8, "0 0 72 72 re f", dictionary! {}, dictionary! {});
    doc.reference_table.cross_reference_type = XrefType::CrossReferenceTable;
    let mut bytes = save(doc);
    assert!(compress(&bytes, &OPTIONS).is_ok());
    // Point the table entry of object 1 (the page content) at object 2.
    let at = bytes.windows(7).position(|w| w == b"1 0 obj").unwrap();
    let other = bytes.windows(7).position(|w| w == b"2 0 obj").unwrap();
    let (from, to) = (format!("{at:010} 00000"), format!("{other:010} 00000"));
    let entry = bytes.windows(16).position(|w| w == from.as_bytes()).unwrap();
    bytes[entry..entry + 16].copy_from_slice(to.as_bytes());
    let error = compress(&bytes, &OPTIONS).unwrap_err();
    assert!(matches!(&error, Error::Pdf(m) if m.contains("damaged")), "{error}");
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
