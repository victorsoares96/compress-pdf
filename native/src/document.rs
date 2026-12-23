//! Changes to the document around the images: opening and protecting it,
//! picking pages, joining files, metadata and PDF version.

use std::{
    cell::Cell,
    collections::{BTreeMap, HashMap, HashSet},
    sync::{Arc, Once},
};

use lopdf::{
    encryption::crypt_filters::{Aes128CryptFilter, Aes256CryptFilter, CryptFilter},
    xref::XrefType,
    Dictionary, Document, EncryptionState, EncryptionVersion, LoadOptions, Object, ObjectId, Permissions,
    StringFormat,
};

use crate::engine::{check_complete, deref, filters, int, name, Error, MAX_OBJECT_STREAM_BYTES};

const MAX_TREE_DEPTH: usize = 64;

/// New values for the document info. `None` leaves a field alone.
#[derive(Clone, Debug, Default)]
pub struct Metadata {
    pub title: Option<String>,
    pub author: Option<String>,
    pub subject: Option<String>,
    pub keywords: Option<String>,
    /// Clear the fields above that are not set, and the creator.
    pub strip: bool,
    /// Clear all document info and every XMP block.
    pub sanitize: bool,
}

fn pdf_error(what: &str, error: impl std::fmt::Display) -> Error {
    Error::Pdf(format!("{what}: {error}"))
}

// ---------------------------------------------------------------- open, protect

thread_local! {
    static DECRYPTION_FAILED: Cell<bool> = const { Cell::new(false) };
}

/// lopdf only logs an object it cannot decrypt, and keeps the encrypted bytes.
/// Listening is the one way to find out. It loads encrypted files on the
/// calling thread.
struct DecryptionWatch;

impl log::Log for DecryptionWatch {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.level() <= log::Level::Warn
    }

    fn log(&self, record: &log::Record) {
        if record.args().to_string().contains("could not be fully decrypted") {
            DECRYPTION_FAILED.set(true);
        }
    }

    fn flush(&self) {}
}

fn load(input: &[u8], password: Option<&str>, rebuild: bool) -> Result<Document, Error> {
    static WATCH: Once = Once::new();
    WATCH.call_once(|| {
        // Nothing else in this library logs, so the logger is ours to set.
        if log::set_logger(&DecryptionWatch).is_ok() {
            log::set_max_level(log::LevelFilter::Warn);
        }
    });
    let options = LoadOptions {
        max_decompressed_size: Some(MAX_OBJECT_STREAM_BYTES),
        password: password.map(str::to_owned),
        force_reconstruct: rebuild,
        ..LoadOptions::default()
    };
    DECRYPTION_FAILED.set(false);
    let doc = Document::load_mem_with_options(input, options).map_err(|error| match error {
        lopdf::Error::InvalidPassword => Error::Encrypted,
        other => pdf_error("load", other),
    })?;
    if DECRYPTION_FAILED.get() {
        return Err(Error::Pdf("damaged: an object cannot be decrypted".into()));
    }
    Ok(doc)
}

/// Whether the file names a crypt filter that lopdf did not recognise. It then
/// decrypts with RC4, which turns the content into noise without an error.
fn has_unknown_cipher(doc: &Document) -> bool {
    doc.encryption_state.as_ref().is_some_and(|state| {
        let unknown = |name: &[u8]| {
            !name.is_empty() && name != b"Identity" && !state.crypt_filters().contains_key(name)
        };
        state.version() >= 4 && (unknown(state.default_stream_filter()) || unknown(state.default_string_filter()))
    })
}

/// Some writers use `/Type /CryptAlgorithm` where the standard, and lopdf,
/// want `/CryptFilter`. Same length, so no offset in the file changes.
fn with_standard_filter_type(input: &[u8]) -> Vec<u8> {
    const WRITTEN: &[u8] = b"/CryptAlgorithm";
    const STANDARD: &[u8] = b"/CryptFilter   ";
    let mut fixed = input.to_vec();
    let mut at = 0;
    while let Some(found) = fixed[at..].windows(WRITTEN.len()).position(|w| w == WRITTEN) {
        at += found;
        fixed[at..at + STANDARD.len()].copy_from_slice(STANDARD);
    }
    fixed
}

/// Load a PDF, decrypting it if needed, without its unused objects.
pub fn open(input: &[u8], password: Option<&str>) -> Result<Document, Error> {
    open_with(input, password, false).or_else(|error| match error {
        // The table may point at the wrong places while every object is there.
        Error::Pdf(_) => open_with(input, password, true).map_err(|_| error),
        _ => Err(error),
    })
}

fn open_with(input: &[u8], password: Option<&str>, rebuild: bool) -> Result<Document, Error> {
    let mut doc = load(input, password, rebuild)?;
    if has_unknown_cipher(&doc) {
        doc = load(&with_standard_filter_type(input), password, rebuild)?;
        if has_unknown_cipher(&doc) {
            return Err(Error::Pdf("unknown encryption method".into()));
        }
    }
    if doc.trailer.has(b"Encrypt") {
        return Err(Error::Encrypted);
    }
    // Unused objects first: damage in them does not matter.
    doc.prune_objects();
    check_complete(&doc)?;
    Ok(doc)
}

/// Encrypt with AES: 256-bit, or 128-bit when an older PDF version is asked for.
pub fn protect(
    doc: &mut Document,
    password: &str,
    permissions: Option<Permissions>,
    version: Option<f32>,
) -> Result<(), Error> {
    let mut random = [0u8; 48];
    getrandom::fill(&mut random).map_err(|e| pdf_error("encrypt", e))?;
    let (key, id) = random.split_at(32);
    if !doc.trailer.has(b"ID") {
        let id = Object::String(id.to_vec(), StringFormat::Hexadecimal);
        doc.trailer.set("ID", vec![id.clone(), id]);
    }
    let permissions = permissions.unwrap_or_default();
    let name = b"StdCF".to_vec();
    let filter = |f: Arc<dyn CryptFilter>| BTreeMap::from([(name.clone(), f)]);
    let version = if version.is_some_and(|v| v < 1.7) {
        EncryptionVersion::V4 {
            document: doc,
            encrypt_metadata: true,
            crypt_filters: filter(Arc::new(Aes128CryptFilter)),
            stream_filter: name.clone(),
            string_filter: name.clone(),
            owner_password: password,
            user_password: password,
            permissions,
        }
    } else {
        EncryptionVersion::V5 {
            encrypt_metadata: true,
            crypt_filters: filter(Arc::new(Aes256CryptFilter)),
            file_encryption_key: key,
            stream_filter: name.clone(),
            string_filter: name.clone(),
            owner_password: password,
            user_password: password,
            permissions,
        }
    };
    let state = EncryptionState::try_from(version).map_err(|e| pdf_error("encrypt", e))?;
    doc.encrypt(&state).map_err(|e| pdf_error("encrypt", e))
}

// ---------------------------------------------------------------- metadata

/// Plain ASCII, or UTF-16BE with a byte order mark.
fn text_string(value: &str) -> Object {
    if value.bytes().all(|b| (32..127).contains(&b)) {
        return Object::String(value.into(), StringFormat::Literal);
    }
    let bytes = [0xFEFF].into_iter().chain(value.encode_utf16()).flat_map(u16::to_be_bytes).collect();
    Object::String(bytes, StringFormat::Hexadecimal)
}

fn drop_key_everywhere(obj: &mut Object, key: &[u8]) {
    let dict = match obj {
        Object::Array(items) => return items.iter_mut().for_each(|o| drop_key_everywhere(o, key)),
        Object::Dictionary(dict) => dict,
        Object::Stream(stream) => &mut stream.dict,
        _ => return,
    };
    dict.remove(key);
    dict.iter_mut().for_each(|(_, o)| drop_key_everywhere(o, key));
}

pub fn set_metadata(doc: &mut Document, metadata: &Metadata) {
    let fields = [
        ("Title", &metadata.title),
        ("Author", &metadata.author),
        ("Subject", &metadata.subject),
        ("Keywords", &metadata.keywords),
    ];
    let clear = metadata.strip || metadata.sanitize;
    if !clear && fields.iter().all(|(_, value)| value.is_none()) {
        return;
    }
    let mut info = match doc.trailer.get(b"Info").map(|o| deref(doc, o)) {
        Ok(Object::Dictionary(dict)) if !metadata.sanitize => dict.clone(),
        _ => Dictionary::new(),
    };
    for (key, value) in fields {
        match value {
            Some(text) if !text.is_empty() => info.set(key, text_string(text)),
            None if !clear => {}
            _ => {
                info.remove(key.as_bytes());
            }
        }
    }
    if clear {
        info.remove(b"Creator");
    }
    doc.trailer.remove(b"Info");
    if !info.is_empty() {
        let id = doc.add_object(info);
        doc.trailer.set("Info", id);
    }
    // XMP repeats the document info: the old block would contradict the new one.
    if metadata.sanitize {
        doc.objects.values_mut().for_each(|o| drop_key_everywhere(o, b"Metadata"));
    } else if let Ok(catalog) = doc.catalog_mut() {
        catalog.remove(b"Metadata");
    }
}

// ---------------------------------------------------------------- version

/// Oldest PDF version with the features the document uses.
fn needed_version(doc: &Document) -> f32 {
    fn of_dict(doc: &Document, dict: &Dictionary) -> f32 {
        let is = |key: &[u8], value: &[u8]| name(doc, dict, key) == Some(value);
        let filter = filters(doc, dict);
        let opaque = |key: &[u8]| dict.get(key).map_or(true, |o| deref(doc, o).as_float().map_or(true, |v| v >= 1.0));
        if dict.has(b"UserUnit") || is(b"Subtype", b"OpenType") {
            1.6
        } else if dict.has(b"OCProperties")
            || filter.iter().any(|f| f == b"JPXDecode")
            || (is(b"Subtype", b"Image") && int(doc, dict, b"BitsPerComponent") == Some(16))
        {
            1.5
        } else if filter.iter().any(|f| f == b"JBIG2Decode")
            || (dict.has(b"SMask") && !is(b"SMask", b"None"))
            || is(b"S", b"Transparency")
            || (dict.has(b"BM") && !is(b"BM", b"Normal"))
            || !opaque(b"ca")
            || !opaque(b"CA")
        {
            1.4
        } else {
            1.0
        }
    }
    fn of(doc: &Document, obj: &Object) -> f32 {
        let children = |dict: &Dictionary| dict.iter().map(|(_, o)| of(doc, o)).fold(of_dict(doc, dict), f32::max);
        match obj {
            Object::Array(items) => items.iter().map(|o| of(doc, o)).fold(1.0, f32::max),
            Object::Dictionary(dict) => children(dict),
            Object::Stream(stream) => children(&stream.dict),
            _ => 1.0,
        }
    }
    doc.objects.values().map(|o| of(doc, o)).fold(1.0, f32::max)
}

fn current_version(doc: &Document) -> f32 {
    let catalog = doc.catalog().ok().and_then(|c| name(doc, c, b"Version")).and_then(|v| std::str::from_utf8(v).ok());
    [Some(doc.version.as_str()), catalog].into_iter().flatten().filter_map(|v| v.parse().ok()).fold(1.0, f32::max)
}

/// Set the version of the output. Returns whether it may use object and
/// cross-reference streams, which need PDF 1.5.
pub fn set_version(doc: &mut Document, wanted: Option<f32>) -> Result<bool, Error> {
    let version = match wanted {
        Some(wanted) => {
            let needed = needed_version(doc);
            if wanted < needed {
                return Err(Error::Pdf(format!("the document needs PDF {needed:.1}, asked for {wanted:.1}")));
            }
            wanted
        }
        None => current_version(doc).max(1.5),
    };
    doc.version = format!("{version:.1}");
    if let Ok(catalog) = doc.catalog_mut() {
        catalog.remove(b"Version");
    }
    let modern = version >= 1.5;
    if !modern {
        doc.reference_table.cross_reference_type = XrefType::CrossReferenceTable;
    }
    Ok(modern)
}

// ---------------------------------------------------------------- pages

/// Page attributes a page can take from its ancestors.
const INHERITED: [&[u8]; 4] = [b"Resources", b"MediaBox", b"CropBox", b"Rotate"];

fn inherited(doc: &Document, page: &Dictionary, key: &[u8]) -> Option<Object> {
    let mut node = page;
    for _ in 0..MAX_TREE_DEPTH {
        if let Ok(value) = node.get(key) {
            return Some(value.clone());
        }
        node = deref(doc, node.get(b"Parent").ok()?).as_dict().ok()?;
    }
    None
}

fn array(doc: &Document, dict: &Dictionary, key: &[u8]) -> Vec<Object> {
    dict.get(key).ok().and_then(|o| deref(doc, o).as_array().ok()).cloned().unwrap_or_default()
}

/// Copy of `annotations` for a page that is written twice: an annotation
/// belongs to one page only.
fn copy_annotations(doc: &mut Document, annotations: Vec<Object>, page: ObjectId) -> Vec<Object> {
    annotations
        .into_iter()
        .filter_map(|annotation| {
            let mut copy = deref(doc, &annotation).as_dict().ok()?.clone();
            copy.set("P", page);
            // The copy only shows the field; the original stays the editable one.
            for key in [&b"Parent"[..], b"Popup", b"IRT", b"StructParent"] {
                copy.remove(key);
            }
            Some(Object::Reference(doc.add_object(copy)))
        })
        .collect()
}

/// Keep the fields shown on a page that stays, and their ancestors.
fn prune_fields(doc: &mut Document, fields: Vec<Object>, kept: &HashSet<ObjectId>, depth: usize) -> Vec<Object> {
    fields
        .into_iter()
        .filter(|field| {
            let Ok(id) = field.as_reference() else { return false };
            let Ok(dict) = doc.get_dictionary(id) else { return false };
            let kids = array(doc, dict, b"Kids");
            if kids.is_empty() || depth == 0 {
                return kept.contains(&id);
            }
            let kids = prune_fields(doc, kids, kept, depth - 1);
            let any = !kids.is_empty();
            if let Ok(dict) = doc.get_dictionary_mut(id) {
                dict.set("Kids", kids);
            }
            any
        })
        .collect()
}

fn null_refs(obj: &mut Object, gone: &HashSet<ObjectId>) {
    match obj {
        Object::Reference(id) if gone.contains(id) => *obj = Object::Null,
        Object::Array(items) => items.iter_mut().for_each(|o| null_refs(o, gone)),
        Object::Dictionary(dict) => dict.iter_mut().for_each(|(_, o)| null_refs(o, gone)),
        Object::Stream(stream) => stream.dict.iter_mut().for_each(|(_, o)| null_refs(o, gone)),
        _ => {}
    }
}

/// Keep only `wanted` (1-based), in that order. Pages may repeat.
/// Nothing of a dropped page stays in the file: bookmarks, named targets, tags
/// and form fields can hold its text.
pub fn select_pages(doc: &mut Document, wanted: &[u32]) -> Result<(), Error> {
    let pages = doc.get_pages();
    if wanted.is_empty() || wanted.iter().any(|n| !pages.contains_key(n)) {
        return Err(Error::Pages(pages.len()));
    }
    let root = doc.new_object_id();
    let mut used = HashSet::new();
    let mut kids = Vec::with_capacity(wanted.len());
    let mut widgets = HashSet::new();
    for number in wanted {
        let source = pages[number];
        let mut page = doc.get_dictionary(source).map_err(|e| pdf_error("page", e))?.clone();
        for key in INHERITED {
            if let Some(value) = inherited(doc, &page, key) {
                page.set(key, value);
            }
        }
        page.set("Parent", root);
        page.remove(b"B");
        page.remove(b"StructParents");
        if used.insert(source) {
            widgets.extend(array(doc, &page, b"Annots").iter().filter_map(|a| a.as_reference().ok()));
            doc.objects.insert(source, page.into());
            kids.push(source.into());
        } else {
            let id = doc.new_object_id();
            let annotations = array(doc, &page, b"Annots");
            let copies = copy_annotations(doc, annotations, id);
            page.set("Annots", copies);
            doc.objects.insert(id, page.into());
            kids.push(id.into());
        }
    }
    let mut node = Dictionary::new();
    node.set("Type", "Pages");
    node.set("Count", kids.len() as i64);
    node.set("Kids", kids);
    doc.objects.insert(root, node.into());

    let catalog = doc.catalog().map_err(|e| pdf_error("catalog", e))?.clone();
    let mut form = catalog.get(b"AcroForm").ok().and_then(|o| deref(doc, o).as_dict().ok()).cloned();
    if let Some(form) = &mut form {
        let fields = array(doc, form, b"Fields");
        form.set("Fields", prune_fields(doc, fields, &widgets, MAX_TREE_DEPTH));
        // XFA and the calculation order describe the whole form.
        form.remove(b"XFA");
        form.remove(b"CO");
    }
    let mut names = catalog.get(b"Names").ok().and_then(|o| deref(doc, o).as_dict().ok()).cloned();
    if let Some(names) = &mut names {
        names.remove(b"Dests");
    }
    let catalog = doc.catalog_mut().map_err(|e| pdf_error("catalog", e))?;
    catalog.set("Pages", root);
    for key in ["Outlines", "Dests", "PageLabels", "StructTreeRoot", "MarkInfo", "OpenAction", "Threads"] {
        catalog.remove(key.as_bytes());
    }
    if let Some(form) = form {
        catalog.set("AcroForm", form);
    }
    if let Some(names) = names {
        catalog.set("Names", names);
    }
    let gone: HashSet<ObjectId> = pages.into_values().filter(|id| !used.contains(id)).collect();
    doc.objects.values_mut().for_each(|o| null_refs(o, &gone));
    Ok(())
}

// ---------------------------------------------------------------- merge

/// Entries of a name tree, in file order.
fn name_tree(doc: &Document, node: &Object, depth: usize, out: &mut Vec<(Vec<u8>, Object)>) {
    let Ok(node) = deref(doc, node).as_dict() else { return };
    for pair in array(doc, node, b"Names").as_chunks::<2>().0 {
        if let Ok(key) = deref(doc, &pair[0]).as_str() {
            out.push((key.to_vec(), pair[1].clone()));
        }
    }
    if depth > 0 {
        array(doc, node, b"Kids").iter().for_each(|kid| name_tree(doc, kid, depth - 1, out));
    }
}

fn names_of(doc: &Document, catalog: &Dictionary, key: &[u8]) -> Vec<(Vec<u8>, Object)> {
    let mut out = Vec::new();
    if let Some(tree) =
        catalog.get(b"Names").ok().and_then(|o| deref(doc, o).as_dict().ok()).and_then(|n| n.get(key).ok())
    {
        name_tree(doc, tree, MAX_TREE_DEPTH, &mut out);
    }
    out
}

/// Replace named link targets with the page they stand for. Two files can use
/// one name for different places, and this leaves no names to clash.
fn resolve_named_targets(doc: &mut Document) {
    let Ok(catalog) = doc.catalog() else { return };
    let mut entries = names_of(doc, catalog, b"Dests");
    if let Some(old) = catalog.get(b"Dests").ok().and_then(|o| deref(doc, o).as_dict().ok()) {
        entries.extend(old.iter().map(|(key, value)| (key.clone(), value.clone())));
    }
    let targets: HashMap<Vec<u8>, Object> = entries
        .into_iter()
        .filter_map(|(key, value)| {
            let target = match deref(doc, &value) {
                Object::Dictionary(dict) => deref(doc, dict.get(b"D").ok()?).clone(),
                other => other.clone(),
            };
            matches!(target, Object::Array(_)).then_some((key, target))
        })
        .collect();

    fn resolve(obj: &mut Object, targets: &HashMap<Vec<u8>, Object>) {
        let dict = match obj {
            Object::Array(items) => return items.iter_mut().for_each(|o| resolve(o, targets)),
            Object::Dictionary(dict) => dict,
            Object::Stream(stream) => &mut stream.dict,
            _ => return,
        };
        let goes_to = matches!(dict.get(b"S").and_then(Object::as_name), Ok(b"GoTo"));
        for (key, value) in dict.iter_mut() {
            if key == b"Dest" || (goes_to && key == b"D") {
                let target = match value {
                    Object::Name(n) | Object::String(n, _) => targets.get(n.as_slice()),
                    _ => None,
                };
                if let Some(target) = target {
                    *value = target.clone();
                }
            }
            resolve(value, targets);
        }
    }
    doc.objects.values_mut().for_each(|o| resolve(o, &targets));
}

fn dict_of(doc: &Document, catalog: &Dictionary, key: &[u8]) -> Option<Dictionary> {
    deref(doc, catalog.get(key).ok()?).as_dict().ok().cloned()
}

/// Add the entries of `from` that `into` lacks, one level down as well.
fn union(doc: &Document, into: &mut Dictionary, from: &Dictionary) {
    for (key, value) in from {
        match into.get(key).ok().and_then(|o| deref(doc, o).as_dict().ok()).cloned() {
            Some(mut inner) => {
                if let Ok(more) = deref(doc, value).as_dict() {
                    more.iter().filter(|(k, _)| !inner.has(k)).map(|(k, v)| (k.clone(), v.clone())).collect::<Vec<_>>()
                        .into_iter()
                        .for_each(|(k, v)| inner.set(k, v));
                }
                into.set(key.clone(), inner);
            }
            None if !into.has(key) => into.set(key.clone(), value.clone()),
            None => {}
        }
    }
}

/// One form from several. Fields whose names clash are renamed: with one name
/// they would be one field, and filling one would fill the other.
fn merge_forms(doc: &mut Document, forms: Vec<Dictionary>) -> Option<Dictionary> {
    let mut rest: Vec<_> = forms.into_iter().filter(|form| !array(doc, form, b"Fields").is_empty()).collect();
    if rest.len() < 2 {
        return rest.pop();
    }
    let mut merged = rest.remove(0);
    let title = |doc: &Document, field: &Object| {
        deref(doc, field).as_dict().ok().and_then(|d| deref(doc, d.get(b"T").ok()?).as_str().ok()).map(<[u8]>::to_vec)
    };
    let mut fields = array(doc, &merged, b"Fields");
    let mut taken: HashSet<Vec<u8>> = fields.iter().filter_map(|f| title(doc, f)).collect();
    let mut resources = dict_of(doc, &merged, b"DR").unwrap_or_default();
    merged.remove(b"XFA");
    for form in rest {
        for field in array(doc, &form, b"Fields") {
            if let (Some(old), Ok(id)) = (title(doc, &field), field.as_reference()) {
                let wide = old.starts_with(&[0xFE, 0xFF]);
                let suffixed = |n: usize| {
                    let suffix = format!("_{n}").into_bytes();
                    let suffix = if wide { suffix.into_iter().flat_map(|b| [0, b]).collect() } else { suffix };
                    [old.clone(), suffix].concat()
                };
                let new = std::iter::once(old.clone()).chain((2..).map(suffixed)).find(|t| !taken.contains(t))?;
                if new != old {
                    if let Ok(dict) = doc.get_dictionary_mut(id) {
                        dict.set("T", Object::String(new.clone(), StringFormat::Hexadecimal));
                    }
                }
                taken.insert(new);
            }
            fields.push(field);
        }
        if let Some(more) = dict_of(doc, &form, b"DR") {
            union(doc, &mut resources, &more);
        }
        let mut order = array(doc, &merged, b"CO");
        order.extend(array(doc, &form, b"CO"));
        if !order.is_empty() {
            merged.set("CO", order);
        }
        let flags = int(doc, &merged, b"SigFlags").unwrap_or(0) | int(doc, &form, b"SigFlags").unwrap_or(0);
        if flags != 0 {
            merged.set("SigFlags", flags);
        }
        for key in [&b"DA"[..], b"NeedAppearances"] {
            if let (false, Ok(value)) = (merged.has(key), form.get(key)) {
                merged.set(key, value.clone());
            }
        }
    }
    merged.set("Fields", fields);
    merged.set("DR", resources);
    Some(merged)
}

/// One set of layers from several, so hidden layers stay hidden.
fn merge_layers(doc: &Document, all: Vec<Dictionary>) -> Result<Option<Dictionary>, Error> {
    let mut all = all.into_iter();
    let Some(mut merged) = all.next() else { return Ok(None) };
    let mut config = dict_of(doc, &merged, b"D").unwrap_or_default();
    for other in all {
        let more = dict_of(doc, &other, b"D").unwrap_or_default();
        let base = |d: &Dictionary| name(doc, d, b"BaseState").unwrap_or(b"ON").to_vec();
        if base(&config) != base(&more) {
            return Err(Error::Pdf("cannot join files whose layers start in different states".into()));
        }
        let mut groups = array(doc, &merged, b"OCGs");
        groups.extend(array(doc, &other, b"OCGs"));
        merged.set("OCGs", groups);
        for key in [&b"ON"[..], b"OFF", b"AS", b"Order", b"RBGroups", b"Locked"] {
            let mut items = array(doc, &config, key);
            items.extend(array(doc, &more, key));
            if !items.is_empty() {
                config.set(key, items);
            }
        }
    }
    merged.set("D", config);
    Ok(Some(merged))
}

/// Chain the top-level bookmarks of every file under one root.
fn merge_outlines(doc: &mut Document, roots: &[Dictionary]) -> Option<ObjectId> {
    let end = |root: &Dictionary, key: &[u8]| root.get(key).and_then(Object::as_reference).ok();
    let chains: Vec<_> = roots.iter().filter_map(|root| end(root, b"First").zip(end(root, b"Last"))).collect();
    let (&(first, _), &(_, last)) = (chains.first()?, chains.last()?);
    let root = doc.new_object_id();
    let mut count = 0;
    let mut seen = HashSet::new();
    for &(start, end) in &chains {
        let mut item = Some(start);
        while let Some(id) = item.filter(|id| seen.insert(*id)) {
            let dict = doc.get_dictionary_mut(id).ok()?;
            dict.set("Parent", root);
            count += 1;
            item = (id != end).then(|| dict.get(b"Next").and_then(Object::as_reference).ok()).flatten();
        }
    }
    for pair in chains.windows(2) {
        let ((_, end), (start, _)) = (pair[0], pair[1]);
        doc.get_dictionary_mut(end).ok()?.set("Next", start);
        doc.get_dictionary_mut(start).ok()?.set("Prev", end);
    }
    // Show only the top level: open counts of the parts do not add up simply.
    let mut dict = Dictionary::new();
    dict.set("Type", "Outlines");
    dict.set("First", first);
    dict.set("Last", last);
    dict.set("Count", count);
    doc.objects.insert(root, dict.into());
    Some(root)
}

/// Add `offset` to every object number. References to objects the file does not
/// have become null: they could point into another file after the join.
fn renumber(doc: &mut Document, offset: u32) -> Result<(), Error> {
    fn shift(obj: &mut Object, known: &HashSet<ObjectId>, offset: u32) {
        match obj {
            Object::Reference(id) if known.contains(id) => id.0 += offset,
            Object::Reference(_) => *obj = Object::Null,
            Object::Array(items) => items.iter_mut().for_each(|o| shift(o, known, offset)),
            Object::Dictionary(dict) => dict.iter_mut().for_each(|(_, o)| shift(o, known, offset)),
            Object::Stream(stream) => stream.dict.iter_mut().for_each(|(_, o)| shift(o, known, offset)),
            _ => {}
        }
    }
    let known: HashSet<ObjectId> = doc.objects.keys().copied().collect();
    let highest = known.iter().map(|id| id.0).max().unwrap_or(0);
    doc.max_id = highest.checked_add(offset).ok_or_else(|| Error::Pdf("too many objects".into()))?;
    doc.trailer.iter_mut().for_each(|(_, o)| shift(o, &known, offset));
    doc.objects = std::mem::take(&mut doc.objects)
        .into_iter()
        .map(|((number, generation), mut obj)| {
            shift(&mut obj, &known, offset);
            ((number + offset, generation), obj)
        })
        .collect();
    Ok(())
}

/// Join documents in order.
pub fn merge(mut docs: Vec<Document>) -> Result<Document, Error> {
    if docs.len() == 1 {
        return Ok(docs.remove(0));
    }
    let mut merged = Document::new();
    let mut version = 1.0f32;
    let mut catalogs = Vec::new();
    for (index, mut doc) in docs.into_iter().enumerate() {
        version = version.max(current_version(&doc));
        resolve_named_targets(&mut doc);
        renumber(&mut doc, merged.max_id)?;
        merged.max_id = doc.max_id;
        catalogs.push(doc.catalog().map_err(|e| pdf_error("catalog", e))?.clone());
        if index == 0 {
            merged.trailer = doc.trailer.clone();
        }
        merged.objects.append(&mut doc.objects);
    }
    let doc = &mut merged;
    doc.version = format!("{version:.1}");
    doc.trailer.remove(b"ID");

    // Each page tree becomes a branch of the new one, so what its pages inherit
    // stays the same.
    let root = doc.new_object_id();
    let mut kids = Vec::new();
    let mut count = 0;
    for catalog in &catalogs {
        let id = catalog.get(b"Pages").and_then(Object::as_reference).map_err(|e| pdf_error("pages", e))?;
        let node = doc.get_dictionary(id).map_err(|e| pdf_error("pages", e))?;
        count += int(doc, node, b"Count").ok_or_else(|| Error::Pdf("damaged: a page tree has no count".into()))?;
        doc.get_dictionary_mut(id).map_err(|e| pdf_error("pages", e))?.set("Parent", root);
        kids.push(id.into());
    }
    let mut node = Dictionary::new();
    node.set("Type", "Pages");
    node.set("Kids", kids);
    node.set("Count", count);
    doc.objects.insert(root, node.into());

    let dicts = |doc: &Document, key: &[u8]| catalogs.iter().filter_map(|c| dict_of(doc, c, key)).collect::<Vec<_>>();
    let outlines = dicts(doc, b"Outlines");
    let form = merge_forms(doc, dicts(doc, b"AcroForm"));
    let layers = merge_layers(doc, dicts(doc, b"OCProperties"))?;
    let outlines = merge_outlines(doc, &outlines);

    // Attached files: a name tree is sorted, with unique names.
    let mut attached = BTreeMap::new();
    for (key, value) in catalogs.iter().flat_map(|c| names_of(doc, c, b"EmbeddedFiles")) {
        let unique = std::iter::once(key.clone())
            .chain((2..).map(|n: usize| [key.clone(), format!(" ({n})").into_bytes()].concat()))
            .find(|k| !attached.contains_key(k));
        attached.extend(unique.map(|k| (k, value)));
    }
    let scripts = names_of(doc, &catalogs[0], b"JavaScript");
    let mut names = Dictionary::new();
    for (key, entries) in [("EmbeddedFiles", attached.into_iter().collect()), ("JavaScript", scripts)] {
        if !entries.is_empty() {
            let flat: Vec<Object> = entries
                .into_iter()
                .flat_map(|(k, value)| [Object::String(k, StringFormat::Hexadecimal), value])
                .collect();
            let mut tree = Dictionary::new();
            tree.set("Names", flat);
            names.set(key, tree);
        }
    }

    // The rest comes from the first file. Page labels and tags describe one
    // file, so they cannot stand for the joined one.
    let catalog = doc.catalog_mut().map_err(|e| pdf_error("catalog", e))?;
    for key in ["Dests", "Names", "PageLabels", "StructTreeRoot", "MarkInfo", "Metadata", "Threads"] {
        catalog.remove(key.as_bytes());
    }
    catalog.set("Pages", root);
    let entries = [
        ("AcroForm", form.map(Object::from)),
        ("OCProperties", layers.map(Object::from)),
        ("Outlines", outlines.map(Object::from)),
        ("Names", (!names.is_empty()).then(|| names.into())),
    ];
    for (key, value) in entries {
        match value {
            Some(value) => catalog.set(key, value),
            None => {
                catalog.remove(key.as_bytes());
            }
        }
    }
    Ok(merged)
}
