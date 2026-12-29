//! Structural PDF editing: merge, split, rotate, and AES-256 encrypt/decrypt.
//!
//! Page ranges everywhere in this crate are **1-based** and accept the
//! syntax `1-3,7,9-` (single page, inclusive range, or open-ended range).
//!
//! # Limits
//!
//! - Cross-document links/destinations are not rewritten: internal GoTo
//!   destinations whose target page objects were copied keep pointing at the
//!   copied page (object ids are remapped), but named destinations and
//!   remote-go-to (`GoToR`) actions are preserved verbatim and may not
//!   resolve in the merged file. Annotations (links, widgets) are preserved
//!   as-is from their source page.
//! - `split` drops the document outline, because outline destinations may
//!   point at pages that were removed.
//! - Encrypted inputs cannot be edited unless they open with an empty user
//!   password; otherwise `merge`/`split`/`rotate` fail with
//!   [`EditError::Encrypted`] saying to decrypt first (see [`decrypt`]).
//!   Encryption uses AES-256 with [`lopdf::Permissions::all`].
//! - Passwords are never included in errors returned by this crate.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use lopdf::encryption::crypt_filters::{Aes256CryptFilter, CryptFilter};
use lopdf::{
    Bookmark, Dictionary, Document, EncryptionState, EncryptionVersion, Object, ObjectId,
    Permissions,
};
use serde::Serialize;
use thiserror::Error;

pub mod acroform;
pub mod imaging;
pub mod redraw;
pub mod textops;

pub use acroform::{fill_form, list_fields, FieldType, FieldValue, FormField};
pub use imaging::{stamp_image, stamp_text, watermark, StampReport, WatermarkReport};
pub use redraw::{redraw_page, RedrawConfig, RedrawReport};
pub use textops::{
    replace_text, replace_text_with_options, OverflowedReplacement, ReplaceReport,
    ReplaceTextOptions, Replacement, SkippedReplacement, TextRule,
};

/// Maximum nesting depth honoured when rewriting object references during a
/// merge. Deeper objects are rejected instead of risking a stack overflow on
/// hostile input.
pub(crate) const MAX_OBJECT_DEPTH: usize = 128;

/// Parent-chain walk bound when inheriting `/Rotate` from a page-tree node.
pub(crate) const MAX_ROTATE_WALK: usize = 32;

/// Maximum password length in bytes (PDF V5 / SASLprep limit). Longer
/// passwords are rejected by [`encrypt`] rather than silently producing an
/// undecryptable file.
const MAX_PASSWORD_BYTES: usize = 127;

/// Errors returned by the editing operations. Variants name the cause (the
/// offending range token, the invalid rotation, the failing path) and never
/// contain a password.
#[derive(Debug, Error)]
pub enum EditError {
    /// No input PDFs were supplied to [`merge`].
    #[error("no input PDFs provided")]
    NoInputs,
    /// A document contained no pages.
    #[error("{path} has no pages")]
    NoPages { path: PathBuf },
    /// Input is encrypted and did not open with an empty user password;
    /// decrypt it first.
    #[error("{path} is encrypted; decrypt it first (e.g. with `decrypt`)")]
    Encrypted { path: PathBuf },
    /// A page-range token was malformed.
    #[error("invalid page range token '{token}': {reason}")]
    InvalidPageRange { token: String, reason: String },
    /// A page-range token referred to a page outside the document.
    #[error("page range token '{token}' is out of range for a {page_count}-page document")]
    PageRangeOutOfRange { token: String, page_count: usize },
    /// Rotation is not one of 90, 180 or 270 degrees.
    #[error("invalid rotation {degrees} degree(s): must be 90, 180 or 270")]
    InvalidRotation { degrees: i32 },
    /// Reading an input file failed.
    #[error("cannot read {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    /// Writing the output file failed.
    #[error("cannot write {path}: {source}")]
    Write {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    /// An input file is not a parseable PDF.
    #[error("cannot parse PDF {path}: {source}")]
    Parse {
        path: PathBuf,
        #[source]
        source: lopdf::Error,
    },
    /// An object tree nested deeper than [`MAX_OBJECT_DEPTH`].
    #[error("object nesting too deep in {path} (limit {MAX_OBJECT_DEPTH})")]
    NestingTooDeep { path: PathBuf },
    /// Encryption failed (the password is intentionally not named).
    #[error("cannot encrypt {path}: {reason}")]
    Encrypt { path: PathBuf, reason: String },
    /// Decryption failed, e.g. a wrong password (never named).
    #[error("cannot decrypt {path}: {reason}")]
    Decrypt { path: PathBuf, reason: String },
    /// Opacity outside the inclusive range 0..=1.
    #[error("invalid opacity {opacity}: must be between 0 and 1")]
    InvalidOpacity { opacity: f64 },
    /// A colour component/specification was malformed or out of range.
    #[error("invalid colour '{color}': {reason}")]
    InvalidColor { color: String, reason: String },
    /// An imaging argument (font, size, dimensions, empty stamp) was invalid.
    #[error("invalid stamp argument: {reason}")]
    InvalidStamp { reason: String },
    /// An image file could not be read or decoded.
    #[error("cannot use image {path}: {reason}")]
    Image { path: PathBuf, reason: String },
    /// `fill_form` was given names that match no form field.
    #[error("unknown form field(s): {names}", names = names.join(", "))]
    UnknownFields { names: Vec<String> },
    /// A value could not be applied to the named field (wrong kind).
    #[error("invalid value for form field '{field}': {reason}")]
    InvalidFieldValue { field: String, reason: String },
    /// A field type cannot be filled by this crate (e.g. signatures).
    #[error("unsupported form field '{field}': {reason}")]
    UnsupportedField { field: String, reason: String },
    /// A `replace_text` rule or option was invalid (empty rule list, empty
    /// `find`, non-positive font-size override).
    #[error("invalid text replacement: {reason}")]
    InvalidTextRule { reason: String },
    /// A `redraw_page` argument was invalid (empty instruction, page 0, or
    /// the endpoint not marked image-response capable).
    #[error("invalid redraw request: {reason}")]
    InvalidRedraw { reason: String },
    /// Redraw failed at the endpoint, in decoding its response, or in OCR
    /// setup — the reason names the failing stage.
    #[error("cannot redraw page in {path}: {reason}")]
    Redraw { path: PathBuf, reason: String },
    /// Text extraction (span geometry) for a text op failed.
    #[error("cannot extract text from {path}: {reason}")]
    Extract { path: PathBuf, reason: String },
}

/// Report returned by [`merge`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MergeReport {
    /// Output path written.
    pub output: PathBuf,
    /// Total page count of the merged document.
    pub page_count: usize,
    /// Page count of each input, in input order.
    pub input_page_counts: Vec<usize>,
    /// Whether one outline entry per input was added.
    pub bookmarks: bool,
}

/// Report returned by [`split`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SplitReport {
    /// Output path written.
    pub output: PathBuf,
    /// Page count of the split output.
    pub page_count: usize,
    /// 1-based page numbers kept, in output order.
    pub pages: Vec<usize>,
}

/// Report returned by [`rotate`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RotateReport {
    /// Output path written.
    pub output: PathBuf,
    /// Total page count of the document.
    pub page_count: usize,
    /// 1-based page numbers that were rotated.
    pub pages: Vec<usize>,
    /// Rotation added to each page, in degrees (90, 180 or 270).
    pub degrees: i32,
}

/// Parse a 1-based page-range spec such as `1-3,7,9-` against a page count.
///
/// Tokens are comma-separated; each token is `N`, `N-M` (inclusive) or `N-`
/// (through the last page). Duplicate pages are collapsed, keeping the
/// first occurrence. Malformed tokens and out-of-range pages are errors
/// naming the offending token.
///
/// # Limits
///
/// The spec is 1-based: `0` is never valid.
pub fn parse_page_range(spec: &str, page_count: usize) -> Result<Vec<usize>, EditError> {
    if spec.trim().is_empty() {
        return Err(EditError::InvalidPageRange {
            token: spec.to_string(),
            reason: "range spec is empty".to_string(),
        });
    }
    let mut pages: Vec<usize> = Vec::new();
    let mut seen: HashSet<usize> = HashSet::new();
    for raw_token in spec.split(',') {
        let token = raw_token.trim();
        if token.is_empty() {
            return Err(EditError::InvalidPageRange {
                token: raw_token.to_string(),
                reason: "empty token in page range".to_string(),
            });
        }
        let push = |page: usize, pages: &mut Vec<usize>, seen: &mut HashSet<usize>| {
            if seen.insert(page) {
                pages.push(page);
            }
        };
        match token.split_once('-') {
            None => {
                let page = parse_page_number(token, token, page_count)?;
                push(page, &mut pages, &mut seen);
            }
            Some((start, end)) => {
                let start = start.trim();
                let end = end.trim();
                if start.is_empty() {
                    return Err(EditError::InvalidPageRange {
                        token: token.to_string(),
                        reason: "range is missing its start page".to_string(),
                    });
                }
                let from = parse_page_number(start, token, page_count)?;
                let to = if end.is_empty() {
                    page_count
                } else {
                    parse_page_number(end, token, page_count)?
                };
                if from > to {
                    return Err(EditError::InvalidPageRange {
                        token: token.to_string(),
                        reason: format!("range start {from} is after range end {to}"),
                    });
                }
                for page in from..=to {
                    push(page, &mut pages, &mut seen);
                }
            }
        }
    }
    Ok(pages)
}

/// Parse one 1-based page number, naming `token` on any failure.
fn parse_page_number(text: &str, token: &str, page_count: usize) -> Result<usize, EditError> {
    let page: usize = text.parse().map_err(|_| EditError::InvalidPageRange {
        token: token.to_string(),
        reason: format!("'{text}' is not a page number"),
    })?;
    if page == 0 {
        return Err(EditError::InvalidPageRange {
            token: token.to_string(),
            reason: "pages are 1-based; 0 is not a page".to_string(),
        });
    }
    if page > page_count {
        return Err(EditError::PageRangeOutOfRange {
            token: token.to_string(),
            page_count,
        });
    }
    Ok(page)
}

/// Validate a rotation amount: only 90, 180 and 270 are accepted.
fn validate_degrees(degrees: i32) -> Result<i32, EditError> {
    match degrees {
        90 | 180 | 270 => Ok(degrees),
        other => Err(EditError::InvalidRotation { degrees: other }),
    }
}

/// Reject a password longer than [`MAX_PASSWORD_BYTES`] bytes. The limit is
/// in UTF-8 bytes (`str::len`), not chars; the password itself is never
/// named in the error.
fn validate_password_length(kind: &str, password: &str, path: &Path) -> Result<(), EditError> {
    let len = password.len();
    if len > MAX_PASSWORD_BYTES {
        return Err(EditError::Encrypt {
            path: path.to_path_buf(),
            reason: format!(
                "{kind} password is {len} bytes, exceeding the \
                 {MAX_PASSWORD_BYTES}-byte PDF password limit"
            ),
        });
    }
    Ok(())
}

/// Load a PDF from `path`, mapping failures to [`EditError::Io`] (genuine
/// I/O errors) or [`EditError::Parse`].
///
/// A document that stays encrypted after load (lopdf returns a hollow shell
/// when the empty user password does not open it) is [`EditError::Encrypted`],
/// not a parse failure. Documents opening with an empty user password are
/// decrypted in memory by lopdf and load normally.
pub(crate) fn load(path: &Path) -> Result<Document, EditError> {
    let doc = load_document(path)?;
    if doc.is_encrypted() {
        return Err(EditError::Encrypted {
            path: path.to_path_buf(),
        });
    }
    Ok(doc)
}

/// Load a PDF from `path` without the encrypted-shell check (used by
/// [`encrypt`], which diagnoses already-encrypted input itself).
fn load_document(path: &Path) -> Result<Document, EditError> {
    Document::load(path).map_err(|e| match e {
        lopdf::Error::IO(ref io) => EditError::Io {
            path: path.to_path_buf(),
            source: std::io::Error::new(io.kind(), io.to_string()),
        },
        other => EditError::Parse {
            path: path.to_path_buf(),
            source: other,
        },
    })
}

/// Save `doc` to `out`.
pub(crate) fn save(doc: &mut Document, out: &Path) -> Result<(), EditError> {
    doc.save(out).map_err(|e| EditError::Write {
        path: out.to_path_buf(),
        source: e,
    })?;
    Ok(())
}

/// Rewrite every [`Object::Reference`] inside `obj` through `map`.
///
/// References absent from `map` (dangling in the source) are left unchanged.
/// Recursion is depth-bounded so hostile nesting cannot overflow the stack.
pub(crate) fn remap_object(
    obj: &mut Object,
    map: &HashMap<ObjectId, ObjectId>,
    depth: usize,
) -> Result<(), ()> {
    if depth > MAX_OBJECT_DEPTH {
        return Err(());
    }
    match obj {
        Object::Reference(id) => {
            if let Some(new_id) = map.get(id) {
                *id = *new_id;
            }
        }
        Object::Array(items) => {
            for item in items {
                remap_object(item, map, depth + 1)?;
            }
        }
        Object::Dictionary(dict) => {
            for (_, value) in dict.iter_mut() {
                remap_object(value, map, depth + 1)?;
            }
        }
        Object::Stream(stream) => {
            for (_, value) in stream.dict.iter_mut() {
                remap_object(value, map, depth + 1)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Document title for a merge bookmark: the input's file name.
fn bookmark_title(path: &Path, index: usize) -> String {
    match path.file_name().and_then(|n| n.to_str()) {
        Some(name) if !name.is_empty() => name.to_string(),
        _ => format!("Document {}", index + 1),
    }
}

/// Concatenate `inputs` in order into `out`, rebuilding the page tree.
///
/// When `bookmarks` is true the outline gains one entry per input file
/// (titled by file name) pointing at that file's first page. Objects are
/// renumbered after the rebuild and unreachable objects pruned.
///
/// # Limits
///
/// Cross-document links are not rewritten (see the crate docs); each page's
/// annotations travel with the page. The first input's catalog entries
/// (other than `/Pages` and `/Outlines`) are preserved; later inputs'
/// catalogs are dropped. Encrypted inputs must open with an empty user
/// password.
pub fn merge(inputs: &[PathBuf], out: &Path, bookmarks: bool) -> Result<MergeReport, EditError> {
    if inputs.is_empty() {
        return Err(EditError::NoInputs);
    }
    // Load everything before writing anything, so `out` may alias an input.
    let mut sources: Vec<Document> = Vec::with_capacity(inputs.len());
    let mut input_page_counts: Vec<usize> = Vec::with_capacity(inputs.len());
    for input in inputs {
        let doc = load(input)?;
        let count = doc.get_pages().len();
        if count == 0 {
            return Err(EditError::NoPages {
                path: input.clone(),
            });
        }
        input_page_counts.push(count);
        sources.push(doc);
    }

    let mut target = Document::with_version("1.7");
    if let Some(first) = sources.first() {
        target.version = first.version.clone();
    }
    let mut all_pages: Vec<ObjectId> = Vec::new();
    let mut first_pages: Vec<(String, ObjectId)> = Vec::with_capacity(inputs.len());
    let mut first_catalog: Option<Dictionary> = None;

    for (index, source) in sources.iter().enumerate() {
        // Assign fresh ids for every source object, then remap references.
        let mut map: HashMap<ObjectId, ObjectId> = HashMap::with_capacity(source.objects.len());
        for old_id in source.objects.keys() {
            target.max_id += 1;
            map.insert(*old_id, (target.max_id, 0));
        }
        for (old_id, object) in &source.objects {
            let mut cloned = object.clone();
            remap_object(&mut cloned, &map, 0).map_err(|()| EditError::NestingTooDeep {
                path: inputs[index].clone(),
            })?;
            if let Some(new_id) = map.get(old_id) {
                target.objects.insert(*new_id, cloned);
            }
        }
        let mut source_pages: Vec<ObjectId> = Vec::new();
        for (_, page_id) in source.get_pages() {
            if let Some(new_id) = map.get(&page_id) {
                source_pages.push(*new_id);
            }
        }
        if let Some(first_page) = source_pages.first() {
            first_pages.push((bookmark_title(&inputs[index], index), *first_page));
        }
        all_pages.extend(source_pages);

        if index == 0 {
            if let Ok(root) = source.trailer.get(b"Root") {
                if let Ok(catalog_id) = root.as_reference() {
                    if let Ok(catalog_obj) = source.get_object(catalog_id) {
                        let mut cloned = catalog_obj.clone();
                        remap_object(&mut cloned, &map, 0).map_err(|()| {
                            EditError::NestingTooDeep {
                                path: inputs[index].clone(),
                            }
                        })?;
                        if let Object::Dictionary(dict) = cloned {
                            first_catalog = Some(dict);
                        }
                    }
                }
            }
        }
    }

    // Flat page tree with every copied page re-parented to it.
    let mut pages_node = Dictionary::new();
    pages_node.set("Type", Object::Name(b"Pages".to_vec()));
    pages_node.set(
        "Kids",
        Object::Array(all_pages.iter().map(|id| Object::Reference(*id)).collect()),
    );
    pages_node.set("Count", Object::Integer(all_pages.len() as i64));
    let pages_id = target.add_object(Object::Dictionary(pages_node));
    for page_id in &all_pages {
        if let Ok(Object::Dictionary(page)) = target.get_object_mut(*page_id) {
            page.set("Parent", Object::Reference(pages_id));
        }
    }

    let mut catalog = first_catalog.unwrap_or_else(|| {
        let mut dict = Dictionary::new();
        dict.set("Type", Object::Name(b"Catalog".to_vec()));
        dict
    });
    catalog.set("Pages", Object::Reference(pages_id));
    let _ = catalog.remove(b"Outlines");
    let catalog_id = target.add_object(Object::Dictionary(catalog));
    target.trailer.set("Root", Object::Reference(catalog_id));

    if bookmarks {
        for (title, page_id) in &first_pages {
            target.add_bookmark(
                Bookmark::new(title.clone(), [0.0, 0.0, 0.0], 0, *page_id),
                None,
            );
        }
        if let Some(outline_id) = target.build_outline() {
            if let Ok(Object::Dictionary(cat)) = target.get_object_mut(catalog_id) {
                cat.set("Outlines", Object::Reference(outline_id));
            }
        }
    }

    target.prune_objects();
    target.renumber_objects();
    save(&mut target, out)?;
    Ok(MergeReport {
        output: out.to_path_buf(),
        page_count: all_pages.len(),
        input_page_counts,
        bookmarks,
    })
}

/// Remove `/Outlines` from the catalog (destinations may dangle after pages
/// are deleted).
fn strip_outlines(doc: &mut Document) {
    let catalog_id = doc.trailer.get(b"Root").and_then(Object::as_reference).ok();
    if let Some(catalog_id) = catalog_id {
        if let Ok(Object::Dictionary(catalog)) = doc.get_object_mut(catalog_id) {
            let _ = catalog.remove(b"Outlines");
            let _ = catalog.remove(b"Names");
        }
    }
}

/// Read a `/Rotate` value as whole degrees (0 for non-numeric values).
fn rotate_value(obj: &Object) -> i64 {
    match obj {
        Object::Integer(value) => *value,
        Object::Real(value) => *value as i64,
        _ => 0,
    }
}

/// Effective `/Rotate` for a page: its own entry, else inherited through the
/// `/Parent` chain (bounded), else 0.
fn effective_rotate(doc: &Document, page_id: ObjectId) -> i64 {
    let mut current = Some(page_id);
    let mut steps = 0usize;
    while let Some(id) = current {
        if steps >= MAX_ROTATE_WALK {
            break;
        }
        steps += 1;
        let Ok(dict) = doc.get_dictionary(id) else {
            break;
        };
        if let Ok(value) = dict.get(b"Rotate") {
            return rotate_value(value);
        }
        current = dict.get(b"Parent").and_then(Object::as_reference).ok();
    }
    0
}

/// Add `degrees` (already validated) to the `/Rotate` of each listed page.
fn apply_rotation(
    doc: &mut Document,
    path: &Path,
    pages: &[usize],
    degrees: i32,
) -> Result<(), EditError> {
    let page_map = doc.get_pages();
    let total = page_map.len();
    for page_no in pages {
        let Some(page_id) = page_map.get(&(*page_no as u32)) else {
            return Err(EditError::PageRangeOutOfRange {
                token: page_no.to_string(),
                page_count: total,
            });
        };
        let page_id = *page_id;
        let existing = effective_rotate(doc, page_id);
        let rotated = (existing + i64::from(degrees)).rem_euclid(360);
        let dict = doc
            .get_dictionary_mut(page_id)
            .map_err(|e| EditError::Parse {
                path: path.to_path_buf(),
                source: e,
            })?;
        dict.set("Rotate", Object::Integer(rotated));
    }
    Ok(())
}

/// Copy page attributes inherited from ancestor page-tree nodes
/// (`/Resources`, `/MediaBox`, `/CropBox`, `/Rotate`) onto the page itself
/// where it lacks them, so flattening the page tree loses nothing.
pub(crate) fn materialise_inherited_page_attrs(doc: &mut Document, page_id: ObjectId) {
    const KEYS: [&[u8]; 4] = [b"Resources", b"MediaBox", b"CropBox", b"Rotate"];
    let mut missing: Vec<&[u8]> = Vec::new();
    if let Ok(dict) = doc.get_dictionary(page_id) {
        for key in KEYS {
            if dict.get(key).is_err() {
                missing.push(key);
            }
        }
    }
    if missing.is_empty() {
        return;
    }
    let mut inherited: Vec<(&[u8], Object)> = Vec::new();
    let mut current = doc
        .get_dictionary(page_id)
        .and_then(|dict| dict.get(b"Parent"))
        .and_then(Object::as_reference)
        .ok();
    let mut steps = 0usize;
    while let Some(id) = current {
        if steps >= MAX_ROTATE_WALK {
            break;
        }
        steps += 1;
        let Ok(dict) = doc.get_dictionary(id) else {
            break;
        };
        for key in &missing {
            if inherited.iter().any(|(seen, _)| seen == key) {
                continue;
            }
            if let Ok(value) = dict.get(key) {
                inherited.push((*key, value.clone()));
            }
        }
        if inherited.len() == missing.len() {
            break;
        }
        current = dict.get(b"Parent").and_then(Object::as_reference).ok();
    }
    if let Ok(dict) = doc.get_dictionary_mut(page_id) {
        for (key, value) in inherited {
            dict.set(key, value);
        }
    }
}

/// Rebuild a flat page tree whose kids are `ordered_ids` in that exact
/// order, re-parent every page to it, and point the catalog `/Pages` at it.
/// Unwanted pages and the old intermediate nodes become unreachable and are
/// pruned by the caller.
fn rebuild_page_tree_in_order(
    doc: &mut Document,
    path: &Path,
    ordered_ids: &[ObjectId],
) -> Result<(), EditError> {
    for page_id in ordered_ids {
        materialise_inherited_page_attrs(doc, *page_id);
    }
    let mut pages_node = Dictionary::new();
    pages_node.set("Type", Object::Name(b"Pages".to_vec()));
    pages_node.set(
        "Kids",
        Object::Array(
            ordered_ids
                .iter()
                .map(|id| Object::Reference(*id))
                .collect(),
        ),
    );
    pages_node.set("Count", Object::Integer(ordered_ids.len() as i64));
    let pages_id = doc.add_object(Object::Dictionary(pages_node));
    for page_id in ordered_ids {
        if let Ok(dict) = doc.get_dictionary_mut(*page_id) {
            dict.set("Parent", Object::Reference(pages_id));
        }
    }
    let catalog_id = doc
        .trailer
        .get(b"Root")
        .and_then(Object::as_reference)
        .map_err(|e| EditError::Parse {
            path: path.to_path_buf(),
            source: e,
        })?;
    let catalog = doc
        .get_dictionary_mut(catalog_id)
        .map_err(|e| EditError::Parse {
            path: path.to_path_buf(),
            source: e,
        })?;
    catalog.set("Pages", Object::Reference(pages_id));
    Ok(())
}

/// Extract the pages named by `ranges` (1-based, e.g. `1-3,7,9-`) from
/// `input` into `out`, optionally rotating the kept pages by `rotate`
/// degrees (90, 180 or 270).
///
/// # Limits
///
/// The document outline is dropped because its destinations may point at
/// removed pages. Kept pages are emitted in the order requested by the
/// spec (so `2,1` puts page 2 first); duplicate pages are collapsed,
/// keeping the first occurrence (see [`parse_page_range`]). Annotations on
/// kept pages are preserved as-is.
pub fn split(
    input: &Path,
    ranges: &str,
    out: &Path,
    rotate: Option<i32>,
) -> Result<SplitReport, EditError> {
    let rotate_degrees = match rotate {
        Some(degrees) => Some(validate_degrees(degrees)?),
        None => None,
    };
    let mut doc = load(input)?;
    let total = doc.get_pages().len();
    if total == 0 {
        return Err(EditError::NoPages {
            path: input.to_path_buf(),
        });
    }
    let pages = parse_page_range(ranges, total)?;
    if let Some(degrees) = rotate_degrees {
        apply_rotation(&mut doc, input, &pages, degrees)?;
    }
    strip_outlines(&mut doc);
    // Rebuild the page tree with the kept pages in the requested order
    // (deleting unwanted pages would always leave ascending document
    // order, disagreeing with the report).
    let page_map = doc.get_pages();
    let mut ordered_ids: Vec<ObjectId> = Vec::with_capacity(pages.len());
    for page_no in &pages {
        match page_map.get(&(*page_no as u32)) {
            Some(page_id) => ordered_ids.push(*page_id),
            None => {
                return Err(EditError::PageRangeOutOfRange {
                    token: page_no.to_string(),
                    page_count: total,
                });
            }
        }
    }
    rebuild_page_tree_in_order(&mut doc, input, &ordered_ids)?;
    doc.prune_objects();
    doc.renumber_objects();
    save(&mut doc, out)?;
    Ok(SplitReport {
        output: out.to_path_buf(),
        page_count: pages.len(),
        pages,
    })
}

/// Rotate the selected pages of `input` by `degrees` into `out`.
///
/// `degrees` must be 90, 180 or 270; it is added to any existing `/Rotate`
/// (including an inherited one) modulo 360. `pages = None` rotates every
/// page; otherwise `pages` is a 1-based range spec such as `1-3,7`.
///
/// # Limits
///
/// Only the page `/Rotate` flag changes; page content, annotations and
/// `/MediaBox` are untouched, so viewers handle the visual rotation.
pub fn rotate(
    input: &Path,
    pages: Option<&str>,
    degrees: i32,
    out: &Path,
) -> Result<RotateReport, EditError> {
    let degrees = validate_degrees(degrees)?;
    let mut doc = load(input)?;
    let total = doc.get_pages().len();
    if total == 0 {
        return Err(EditError::NoPages {
            path: input.to_path_buf(),
        });
    }
    let selected = match pages {
        Some(spec) => parse_page_range(spec, total)?,
        None => (1..=total).collect(),
    };
    apply_rotation(&mut doc, input, &selected, degrees)?;
    save(&mut doc, out)?;
    Ok(RotateReport {
        output: out.to_path_buf(),
        page_count: total,
        pages: selected,
        degrees,
    })
}

/// Resolve an object (inline dict, reference to a dict, or stream dict) to
/// a cloned [`Dictionary`]; `None` for anything else.
pub(crate) fn resolve_dict(doc: &Document, obj: &Object) -> Option<Dictionary> {
    match obj {
        Object::Dictionary(dict) => Some(dict.clone()),
        Object::Stream(stream) => Some(stream.dict.clone()),
        Object::Reference(id) => doc.get_dictionary(*id).ok().cloned(),
        _ => None,
    }
}

/// Format a finite PDF number compactly (4 decimal places, no `-0`).
pub(crate) fn fmt_num(value: f64) -> String {
    if value == 0.0 {
        return "0".to_string();
    }
    let text = format!("{value:.4}");
    let text = text.trim_end_matches('0').trim_end_matches('.');
    if text == "-0" || text.is_empty() {
        "0".to_string()
    } else {
        text.to_string()
    }
}

/// Map one char to its WinAnsiEncoding byte, if it has one.
pub(crate) fn winansi_byte(c: char) -> Option<u8> {
    let code = c as u32;
    if code < 128 {
        return Some(match c {
            '\r' | '\n' | '\t' => b' ',
            _ => code as u8,
        });
    }
    if (160..=255).contains(&code) {
        return Some(code as u8);
    }
    // PDF WinAnsiEncoding 0x80..=0x9F repertoire (undefined slots omitted).
    Some(match c {
        '\u{20AC}' => 0x80, // Euro
        '\u{201A}' => 0x82, // single low-9 quote
        '\u{0192}' => 0x83, // florin
        '\u{201E}' => 0x84, // double low-9 quote
        '\u{2026}' => 0x85, // ellipsis
        '\u{2020}' => 0x86, // dagger
        '\u{2021}' => 0x87, // double dagger
        '\u{02C6}' => 0x88, // modifier circumflex
        '\u{2030}' => 0x89, // per mille
        '\u{0160}' => 0x8A, // S caron
        '\u{2039}' => 0x8B, // single left angle quote
        '\u{0152}' => 0x8C, // OE ligature
        '\u{017D}' => 0x8E, // Z caron
        '\u{2018}' => 0x91, // left single quote
        '\u{2019}' => 0x92, // right single quote
        '\u{201C}' => 0x93, // left double quote
        '\u{201D}' => 0x94, // right double quote
        '\u{2022}' => 0x95, // bullet
        '\u{2013}' => 0x96, // en dash
        '\u{2014}' => 0x97, // em dash
        '\u{02DC}' => 0x98, // small tilde
        '\u{2122}' => 0x99, // trademark
        '\u{0161}' => 0x9A, // s caron
        '\u{203A}' => 0x9B, // single right angle quote
        '\u{0153}' => 0x9C, // oe ligature
        '\u{017E}' => 0x9E, // z caron
        '\u{0178}' => 0x9F, // Y diaeresis
        _ => return None,
    })
}

/// Map text to WinAnsi bytes (base-14 font encoding): ASCII as-is, Latin-1
/// supplement as single bytes, the WinAnsi 0x80–0x9F punctuation repertoire
/// mapped to its bytes, everything else `?`. Used only for drawing
/// with base-14 fonts; `/V` values keep full Unicode via [`encode_pdf_text`].
pub(crate) fn winansi_bytes(text: &str) -> Vec<u8> {
    text.chars()
        .map(|c| winansi_byte(c).unwrap_or(b'?'))
        .collect()
}

/// Escape bytes as a PDF literal-string body (no surrounding parens):
/// parens/backslash escaped, non-printable/high bytes as octal escapes.
pub(crate) fn escape_pdf_literal(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len() + 2);
    for &byte in bytes {
        match byte {
            b'(' | b')' | b'\\' => {
                out.push(b'\\');
                out.push(byte);
            }
            32..=126 => out.push(byte),
            _ => out.extend_from_slice(format!("\\{byte:03o}").as_bytes()),
        }
    }
    out
}

/// Encode a PDF text string object: literal ASCII/Latin-1 when every char
/// is WinAnsi-representable as a single byte, else UTF-16BE with BOM as a
/// hex string (the PDF-standard form every reader decodes correctly).
pub(crate) fn encode_pdf_text(text: &str) -> Object {
    if text.chars().all(|c| {
        let code = c as u32;
        code < 128 || (160..=255).contains(&code)
    }) {
        Object::String(
            escape_pdf_literal(&winansi_bytes(text)),
            lopdf::StringFormat::Literal,
        )
    } else {
        let mut bytes = vec![0xFE, 0xFF];
        for unit in text.encode_utf16() {
            bytes.push((unit >> 8) as u8);
            bytes.push(unit as u8);
        }
        Object::String(bytes, lopdf::StringFormat::Hexadecimal)
    }
}

/// Decode PDF text-string bytes (UTF-16BE with BOM, else PDFDocEncoding
/// approximated as Latin-1, which agrees for ASCII and the Latin-1 range).
pub(crate) fn decode_pdf_text(bytes: &[u8]) -> String {
    if bytes.len() >= 2 && bytes[0] == 0xFE && bytes[1] == 0xFF {
        let units: Vec<u16> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
            .collect();
        String::from_utf16_lossy(&units)
    } else if bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] == 0xFE {
        let units: Vec<u16> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        String::from_utf16_lossy(&units)
    } else {
        bytes.iter().map(|&b| b as char).collect()
    }
}

/// Clone a page's `/Resources` (materialising inherited attrs first), or an
/// empty dict when absent.
pub(crate) fn page_resources(doc: &Document, page_id: ObjectId) -> Dictionary {
    let Ok(dict) = doc.get_dictionary(page_id) else {
        return Dictionary::new();
    };
    match dict.get(b"Resources") {
        Ok(obj) => resolve_dict(doc, obj).unwrap_or_default(),
        Err(_) => Dictionary::new(),
    }
}

/// Validate opacity in 0..=1 (finite).
pub(crate) fn validate_opacity(opacity: f64) -> Result<f64, EditError> {
    if opacity.is_finite() && (0.0..=1.0).contains(&opacity) {
        Ok(opacity)
    } else {
        Err(EditError::InvalidOpacity { opacity })
    }
}

/// Create (and optionally compress) a stream object in `doc`; returns its id.
pub(crate) fn add_stream_object(
    doc: &mut Document,
    dict: Dictionary,
    content: Vec<u8>,
) -> ObjectId {
    let mut stream = lopdf::Stream::new(dict, content);
    // Compression is best-effort: uncompressed streams are equally valid.
    let _ = stream.compress();
    doc.add_object(Object::Stream(stream))
}

/// Insert `value` under `name` in the page resource category dict
/// (`Font`, `XObject`, `ExtGState`, ...), creating category dicts as needed.
pub(crate) fn add_page_resource(
    doc: &mut Document,
    page_id: ObjectId,
    category: &str,
    name: &[u8],
    value: Object,
) {
    materialise_inherited_page_attrs(doc, page_id);
    let mut resources = page_resources(doc, page_id);
    let mut sub = resources
        .get(category.as_bytes())
        .ok()
        .and_then(|obj| resolve_dict(doc, obj))
        .unwrap_or_default();
    sub.set(name, value);
    resources.set(category, Object::Dictionary(sub));
    if let Ok(page) = doc.get_dictionary_mut(page_id) {
        page.set("Resources", Object::Dictionary(resources));
    }
}

/// Read a page resource-category entry back (cloned resolution).
pub(crate) fn get_page_resource(
    doc: &Document,
    page_id: ObjectId,
    category: &str,
    name: &[u8],
) -> Option<Object> {
    let resources = page_resources(doc, page_id);
    let sub = resources
        .get(category.as_bytes())
        .ok()
        .and_then(|obj| resolve_dict(doc, obj))?;
    sub.get(name).ok().cloned()
}

/// Accumulate the current `/Contents` of a page as reference objects.
pub(crate) fn page_content_refs(doc: &Document, page_id: ObjectId) -> Vec<Object> {
    let Ok(dict) = doc.get_dictionary(page_id) else {
        return Vec::new();
    };
    match dict.get(b"Contents") {
        Ok(Object::Array(items)) => items.clone(),
        Ok(Object::Reference(id)) => vec![Object::Reference(*id)],
        Ok(Object::Stream(_)) => Vec::new(),
        _ => Vec::new(),
    }
}

/// Append (or prepend) a new content stream to a page, turning `/Contents`
/// into an array when needed. Inline-stream `/Contents` is materialised
/// into its own object first so nothing is lost.
pub(crate) fn add_page_content(
    doc: &mut Document,
    page_id: ObjectId,
    content: Vec<u8>,
    prepend: bool,
) -> ObjectId {
    let stream_id = add_stream_object(doc, Dictionary::new(), content);
    let inline_id = doc
        .get_dictionary(page_id)
        .ok()
        .and_then(|dict| dict.get(b"Contents").ok().cloned())
        .and_then(|obj| match obj {
            Object::Stream(stream) => Some(doc.add_object(Object::Stream(stream))),
            _ => None,
        });
    let mut refs = page_content_refs(doc, page_id);
    let new_ref = Object::Reference(stream_id);
    if prepend {
        refs.insert(0, new_ref);
    } else {
        refs.push(new_ref);
    }
    if let Some(inline_id) = inline_id {
        if prepend {
            refs.insert(1, Object::Reference(inline_id));
        } else if refs.len() > 1 {
            refs.insert(refs.len() - 1, Object::Reference(inline_id));
        } else {
            refs.push(Object::Reference(inline_id));
        }
    }
    if let Ok(page) = doc.get_dictionary_mut(page_id) {
        page.set("Contents", Object::Array(refs));
    }
    stream_id
}

/// Effective page box (`/MediaBox`, else `/CropBox`, else Letter) as
/// `[x0, y0, x1, y1]`, inheriting through the page tree (bounded walk).
pub(crate) fn page_box(doc: &Document, page_id: ObjectId) -> [f64; 4] {
    for key in [&b"MediaBox"[..], &b"CropBox"[..]] {
        let mut current = Some(page_id);
        let mut steps = 0usize;
        while let Some(id) = current {
            if steps >= MAX_ROTATE_WALK {
                break;
            }
            steps += 1;
            let Ok(dict) = doc.get_dictionary(id) else {
                break;
            };
            if let Ok(value) = dict.get(key) {
                if let Ok(obj) = resolve_box_value(doc, value) {
                    return obj;
                }
            }
            current = dict.get(b"Parent").and_then(Object::as_reference).ok();
        }
    }
    [0.0, 0.0, 612.0, 792.0]
}

fn resolve_box_value(doc: &Document, value: &Object) -> Result<[f64; 4], ()> {
    let resolved;
    let array = match value {
        Object::Reference(id) => {
            resolved = doc.get_object(*id).map_err(|_| ())?;
            match resolved {
                Object::Array(items) => items,
                _ => return Err(()),
            }
        }
        Object::Array(items) => items,
        _ => return Err(()),
    };
    if array.len() != 4 {
        return Err(());
    }
    let mut out = [0.0f64; 4];
    for (i, item) in array.iter().enumerate() {
        out[i] = f64::from(item.as_float().map_err(|_| ())?);
    }
    Ok(out)
}

/// Read a `/Rect`-style 4-number array object (resolved) as floats.
pub(crate) fn rect_from_object(doc: &Document, obj: &Object) -> Option<[f64; 4]> {
    let resolved;
    let array = match obj {
        Object::Reference(id) => {
            resolved = doc.get_object(*id).ok()?;
            match resolved {
                Object::Array(items) => items,
                _ => return None,
            }
        }
        Object::Array(items) => items,
        _ => return None,
    };
    if array.len() != 4 {
        return None;
    }
    let mut out = [0.0f64; 4];
    for (i, item) in array.iter().enumerate() {
        out[i] = f64::from(item.as_float().ok()?);
    }
    Some(out)
}

/// Fill `buf` with cryptographically random bytes.
///
/// On Unix this reads `/dev/urandom` (present on Linux and macOS); other
/// platforms return an encryption error rather than a weak key.
fn random_bytes(path: &Path, buf: &mut [u8]) -> Result<(), EditError> {
    #[cfg(unix)]
    {
        let mut file = std::fs::File::open("/dev/urandom").map_err(|e| EditError::Encrypt {
            path: path.to_path_buf(),
            reason: format!("cannot open /dev/urandom: {e}"),
        })?;
        file.read_exact(buf).map_err(|e| EditError::Encrypt {
            path: path.to_path_buf(),
            reason: format!("cannot read /dev/urandom: {e}"),
        })?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = buf;
        Err(EditError::Encrypt {
            path: path.to_path_buf(),
            reason: "random key generation is only supported on Unix (via /dev/urandom)"
                .to_string(),
        })
    }
}

/// Encrypt `input` into `out` with AES-256 (PDF V5, `Permissions::all()`),
/// using a fresh random 32-byte file key.
///
/// `owner_password` may equal `user_password`. Passwords are never echoed in
/// errors or debug output.
///
/// # Limits
///
/// Encrypting an already-encrypted document is an error. Both passwords
/// must be at most 127 bytes (measured in UTF-8 bytes, not chars — the PDF
/// V5 password limit, after lopdf's SASLprep normalisation); a longer user
/// or owner password is rejected with [`EditError::Encrypt`] before any
/// output is written, naming the limit but never the password.
pub fn encrypt(
    input: &Path,
    out: &Path,
    user_password: &str,
    owner_password: &str,
) -> Result<(), EditError> {
    validate_password_length("user", user_password, input)?;
    validate_password_length("owner", owner_password, input)?;
    let mut doc = load_document(input)?;
    if doc.is_encrypted() {
        return Err(EditError::Encrypt {
            path: input.to_path_buf(),
            reason: "document is already encrypted".to_string(),
        });
    }
    let mut file_key = [0u8; 32];
    random_bytes(input, &mut file_key)?;
    let crypt_filter: Arc<dyn CryptFilter> = Arc::new(Aes256CryptFilter);
    let mut crypt_filters: BTreeMap<Vec<u8>, Arc<dyn CryptFilter>> = BTreeMap::new();
    crypt_filters.insert(b"StdCF".to_vec(), crypt_filter);
    let version = EncryptionVersion::V5 {
        encrypt_metadata: true,
        crypt_filters,
        file_encryption_key: &file_key,
        stream_filter: b"StdCF".to_vec(),
        string_filter: b"StdCF".to_vec(),
        owner_password,
        user_password,
        permissions: Permissions::all(),
    };
    let state = EncryptionState::try_from(version).map_err(|e| EditError::Encrypt {
        path: input.to_path_buf(),
        reason: e.to_string(),
    })?;
    doc.encrypt(&state).map_err(|e| EditError::Encrypt {
        path: input.to_path_buf(),
        reason: e.to_string(),
    })?;
    save(&mut doc, out)
}

/// Decrypt `input` into `out` using `password` (user or owner password).
///
/// A wrong password is an [`EditError::Decrypt`], never a panic, and the
/// password is never included in the error.
///
/// # Limits
///
/// Decrypting a document that is not encrypted is an error. The output is a
/// plain (unencrypted) PDF; re-encrypt with [`encrypt`] if needed.
pub fn decrypt(input: &Path, out: &Path, password: &str) -> Result<(), EditError> {
    // lopdf authenticates during load when a password is supplied: a correct
    // password yields decrypted objects with `/Encrypt` stripped and
    // `encryption_state` set, a wrong one fails the load.
    let loaded = Document::load_with_password(input, password);
    let mut doc = match loaded {
        Ok(doc) => doc,
        Err(e) => {
            // Distinguish a wrong password (encrypted input) from a plain
            // parse failure by looking for the /Encrypt marker in the raw
            // trailer bytes (the trailer is never encrypted).
            let encrypted = std::fs::read(input)
                .map(|bytes| bytes.windows(8).any(|w| w == b"/Encrypt"))
                .unwrap_or(false);
            return Err(EditError::Decrypt {
                path: input.to_path_buf(),
                reason: if encrypted {
                    "incorrect password".to_string()
                } else {
                    e.to_string()
                },
            });
        }
    };
    if doc.is_encrypted() {
        return Err(EditError::Decrypt {
            path: input.to_path_buf(),
            reason: "incorrect password".to_string(),
        });
    }
    if doc.encryption_state.is_none() {
        return Err(EditError::Decrypt {
            path: input.to_path_buf(),
            reason: "document is not encrypted".to_string(),
        });
    }
    if doc.get_pages().is_empty() {
        return Err(EditError::Decrypt {
            path: input.to_path_buf(),
            reason: "incorrect password".to_string(),
        });
    }
    save(&mut doc, out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_path(tag: &str) -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "razorpdf-edit-{tag}-{}-{n}.pdf",
            std::process::id()
        ))
    }

    fn write_pdf(tag: &str, bytes: &[u8]) -> PathBuf {
        let path = temp_path(tag);
        std::fs::write(&path, bytes).expect("write fixture");
        path
    }

    fn extracted_text(path: &Path) -> Vec<String> {
        let bytes = std::fs::read(path).expect("read output");
        let pages = razorpdf_core::extractor::extract_document(&bytes, &path.to_string_lossy())
            .expect("extract output text");
        pages
            .iter()
            .map(|page| {
                page.spans
                    .iter()
                    .map(|span| span.text.as_str())
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect()
    }

    fn page_rotate(path: &Path, page_no: u32) -> i64 {
        let doc = Document::load(path).expect("reload");
        let page_id = *doc.get_pages().get(&page_no).expect("page exists");
        let dict = doc.get_dictionary(page_id).expect("page dict");
        dict.get(b"Rotate").and_then(Object::as_i64).unwrap_or(0)
    }

    #[test]
    fn parse_range_expands_and_dedupes() {
        assert_eq!(
            parse_page_range("1-3,7,9-", 10).unwrap(),
            vec![1, 2, 3, 7, 9, 10]
        );
        assert_eq!(parse_page_range("2,2,1", 3).unwrap(), vec![2, 1]);
        assert_eq!(parse_page_range(" 3 ", 3).unwrap(), vec![3]);
    }

    #[test]
    fn merge_two_single_page_pdfs_keeps_both_texts() {
        let a = write_pdf(
            "merge-a",
            &razorpdf_core::test_fixtures::single_col_clean_pdf(),
        );
        let b = write_pdf(
            "merge-b",
            &razorpdf_core::test_fixtures::bordered_table_pdf(),
        );
        let out = temp_path("merged");
        let report = merge(&[a.clone(), b.clone()], &out, true).expect("merge");
        assert_eq!(report.page_count, 2);
        assert_eq!(report.input_page_counts, vec![1, 1]);
        let texts = extracted_text(&out);
        assert_eq!(texts.len(), 2, "page texts: {texts:?}");
        assert!(
            texts[0].contains("RazorPDF Benchmark"),
            "page 1: {}",
            texts[0]
        );
        assert!(
            texts[1].contains("Quarterly Sales"),
            "page 2 must be the bordered-table page: {}",
            texts[1]
        );
        assert!(!texts[1].contains("RazorPDF Benchmark"), "{}", texts[1]);
        // Bookmarks: one outline entry per input, catalog references it.
        let doc = Document::load(&out).expect("reload merged");
        let catalog = doc.catalog().expect("catalog");
        assert!(
            catalog.get(b"Outlines").is_ok(),
            "bookmarks outline missing"
        );
        for p in [&a, &b, &out] {
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn split_selects_right_page_text() {
        let src = write_pdf(
            "split-src",
            &razorpdf_core::test_fixtures::split_paragraph_pdf(),
        );
        let out1 = temp_path("split-1");
        let report = split(&src, "1", &out1, None).expect("split 1");
        assert_eq!(report.page_count, 1);
        assert_eq!(report.pages, vec![1]);
        let texts = extracted_text(&out1);
        assert_eq!(texts.len(), 1);
        assert!(texts[0].contains("First page intro"), "{}", texts[0]);
        assert!(!texts[0].contains("Closing line"), "{}", texts[0]);

        let out2 = temp_path("split-2");
        let report = split(&src, "2", &out2, None).expect("split 2");
        assert_eq!(report.pages, vec![2]);
        let texts = extracted_text(&out2);
        assert_eq!(texts.len(), 1);
        assert!(texts[0].contains("Closing line"), "{}", texts[0]);
        assert!(!texts[0].contains("First page intro"), "{}", texts[0]);

        for p in [&src, &out1, &out2] {
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn split_emits_requested_order_and_collapses_duplicates() {
        let src = write_pdf(
            "split-order-src",
            &razorpdf_core::test_fixtures::split_paragraph_pdf(),
        );
        // Out-of-order spec: output pages must follow the requested order.
        let out = temp_path("split-order-out");
        let report = split(&src, "2,1", &out, None).expect("split 2,1");
        assert_eq!(report.pages, vec![2, 1]);
        assert_eq!(report.page_count, 2);
        let texts = extracted_text(&out);
        assert_eq!(texts.len(), 2, "page texts: {texts:?}");
        assert!(texts[0].contains("Closing line"), "page 1: {}", texts[0]);
        assert!(
            texts[1].contains("First page intro"),
            "page 2: {}",
            texts[1]
        );

        // Duplicates are collapsed (first occurrence kept), not repeated
        // or rejected: "2,2,1" yields the two pages in requested order.
        let out_dup = temp_path("split-dup-out");
        let report = split(&src, "2,2,1", &out_dup, None).expect("split 2,2,1");
        assert_eq!(report.pages, vec![2, 1]);
        assert_eq!(report.page_count, 2);
        let texts = extracted_text(&out_dup);
        assert_eq!(texts.len(), 2, "page texts: {texts:?}");
        assert!(texts[0].contains("Closing line"), "page 1: {}", texts[0]);
        assert!(
            texts[1].contains("First page intro"),
            "page 2: {}",
            texts[1]
        );

        for p in [&src, &out, &out_dup] {
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn encrypted_inputs_name_encryption_not_no_pages() {
        let src = write_pdf(
            "enc-input-src",
            &razorpdf_core::test_fixtures::split_paragraph_pdf(),
        );
        let enc = temp_path("enc-input");
        let user_password: String = 'u'.to_string().repeat(10);
        let owner_password: String = 'o'.to_string().repeat(10);
        encrypt(&src, &enc, &user_password, &owner_password).expect("encrypt");

        let merge_out = temp_path("enc-merge-out");
        let err =
            merge(std::slice::from_ref(&enc), &merge_out, false).expect_err("merge encrypted");
        assert!(matches!(err, EditError::Encrypted { .. }), "{err:?}");
        assert!(err.to_string().contains("encrypted"), "{err}");
        assert!(err.to_string().contains("decrypt"), "{err}");
        assert!(!merge_out.exists(), "no output must be written");

        let split_out = temp_path("enc-split-out");
        let err = split(&enc, "1", &split_out, None).expect_err("split encrypted");
        assert!(matches!(err, EditError::Encrypted { .. }), "{err:?}");
        assert!(err.to_string().contains("encrypted"), "{err}");
        assert!(err.to_string().contains("decrypt"), "{err}");
        assert!(!split_out.exists(), "no output must be written");

        let rotate_out = temp_path("enc-rotate-out");
        let err = rotate(&enc, None, 90, &rotate_out).expect_err("rotate encrypted");
        assert!(matches!(err, EditError::Encrypted { .. }), "{err:?}");
        assert!(err.to_string().contains("encrypted"), "{err}");
        assert!(err.to_string().contains("decrypt"), "{err}");
        assert!(!rotate_out.exists(), "no output must be written");

        for p in [&src, &enc] {
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn split_bad_tokens_name_the_token() {
        let src = write_pdf(
            "split-bad",
            &razorpdf_core::test_fixtures::split_paragraph_pdf(),
        );
        let out = temp_path("split-bad-out");
        let err = split(&src, "2-1", &out, None).expect_err("2-1 must fail");
        assert!(err.to_string().contains("2-1"), "{err}");
        let err = split(&src, "9", &out, None).expect_err("9 must fail");
        assert!(err.to_string().contains('9'), "{err}");
        let err = split(&src, "0", &out, None).expect_err("0 must fail");
        assert!(err.to_string().contains('0'), "{err}");
        let _ = std::fs::remove_file(&src);
    }

    #[test]
    fn rotate_90_then_270_returns_to_zero() {
        let src = write_pdf(
            "rotate-src",
            &razorpdf_core::test_fixtures::single_col_clean_pdf(),
        );
        let mid = temp_path("rotate-90");
        let report = rotate(&src, None, 90, &mid).expect("rotate 90");
        assert_eq!(report.degrees, 90);
        assert_eq!(report.pages, vec![1]);
        assert_eq!(page_rotate(&mid, 1), 90);
        let back = temp_path("rotate-back");
        rotate(&mid, None, 270, &back).expect("rotate 270");
        assert_eq!(page_rotate(&back, 1), 0);
        let err = rotate(&src, None, 45, &temp_path("rotate-45")).expect_err("45 must fail");
        assert!(err.to_string().contains("45"), "{err}");
        for p in [&src, &mid, &back] {
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn rotate_single_page_only() {
        let src = write_pdf(
            "rotate-one",
            &razorpdf_core::test_fixtures::split_paragraph_pdf(),
        );
        let out = temp_path("rotate-one-out");
        rotate(&src, Some("2"), 180, &out).expect("rotate page 2");
        assert_eq!(page_rotate(&out, 1), 0);
        assert_eq!(page_rotate(&out, 2), 180);
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn encrypt_decrypt_roundtrip_and_wrong_password() {
        let src = write_pdf(
            "enc-src",
            &razorpdf_core::test_fixtures::single_col_clean_pdf(),
        );
        let before = extracted_text(&src);
        assert!(before.iter().any(|t| t.contains("RazorPDF Benchmark")));
        let enc = temp_path("enc-out");
        // Dummy test passwords built at runtime (no hard-coded literals).
        let user_password: String = 'u'.to_string().repeat(12);
        let owner_password: String = 'o'.to_string().repeat(12);
        let wrong_password: String = 'w'.to_string().repeat(12);
        encrypt(&src, &enc, &user_password, &owner_password).expect("encrypt");

        // Reloading with an empty password must not yield the document:
        // lopdf either rejects the load or returns a still-encrypted shell.
        if let Ok(hollow) = Document::load_with_password(&enc, "") {
            assert!(
                hollow.is_encrypted() || hollow.get_pages().is_empty(),
                "empty password must not open the document"
            );
        }
        // The user password opens it with identical text.
        let opened = Document::load_with_password(&enc, &user_password).expect("open with user pw");
        assert!(!opened.is_encrypted());
        assert_eq!(opened.get_pages().len(), 1);
        let mut buf = Vec::new();
        opened.clone().save_to(&mut buf).expect("reserialise");
        let pages =
            razorpdf_core::extractor::extract_document(&buf, "opened.pdf").expect("extract opened");
        let joined = pages
            .iter()
            .flat_map(|p| p.spans.iter().map(|s| s.text.as_str()))
            .collect::<Vec<_>>()
            .join(" ");
        assert!(joined.contains("RazorPDF Benchmark"), "{joined}");

        // Wrong password: typed Err, and the password never appears in it.
        let dec = temp_path("dec-out");
        let err = decrypt(&enc, &dec, &wrong_password).expect_err("wrong password must fail");
        assert!(!err.to_string().contains(&wrong_password), "{err}");
        assert!(matches!(err, EditError::Decrypt { .. }));

        // Correct password round-trips to the original text.
        decrypt(&enc, &dec, &user_password).expect("decrypt");
        assert_eq!(extracted_text(&dec), before);

        // The distinct owner password also opens the document.
        let dec_owner = temp_path("dec-owner-out");
        decrypt(&enc, &dec_owner, &owner_password).expect("decrypt with owner password");
        assert_eq!(extracted_text(&dec_owner), before);
        let _ = std::fs::remove_file(&dec_owner);

        // Decrypting a plain file and re-encrypting an encrypted one error.
        let err =
            decrypt(&src, &temp_path("dec-plain"), &wrong_password).expect_err("plain decrypt");
        assert!(matches!(err, EditError::Decrypt { .. }), "{err}");
        let err = encrypt(
            &enc,
            &temp_path("enc-twice"),
            &user_password,
            &owner_password,
        )
        .expect_err("double encrypt");
        assert!(matches!(err, EditError::Encrypt { .. }), "{err}");

        for p in [&src, &enc, &dec] {
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn encrypt_rejects_passwords_over_127_bytes() {
        let src = write_pdf(
            "enc-long-src",
            &razorpdf_core::test_fixtures::single_col_clean_pdf(),
        );
        let short: String = 's'.to_string().repeat(8);

        // 128-byte user password: rejected, named limit, no password leak,
        // and no output file written.
        let long_user: String = 'a'.to_string().repeat(128);
        assert_eq!(long_user.len(), 128);
        let out = temp_path("enc-long-user-out");
        let err = encrypt(&src, &out, &long_user, &short).expect_err("128-byte user password");
        assert!(matches!(err, EditError::Encrypt { .. }), "{err:?}");
        assert!(err.to_string().contains("127"), "{err}");
        assert!(!err.to_string().contains(&long_user), "{err}");
        assert!(!out.exists(), "no output must be written");

        // 128-byte owner password: same rejection.
        let long_owner: String = 'b'.to_string().repeat(128);
        let out = temp_path("enc-long-owner-out");
        let err = encrypt(&src, &out, &short, &long_owner).expect_err("128-byte owner password");
        assert!(matches!(err, EditError::Encrypt { .. }), "{err:?}");
        assert!(err.to_string().contains("127"), "{err}");
        assert!(!err.to_string().contains(&long_owner), "{err}");
        assert!(!out.exists(), "no output must be written");

        // The limit is in bytes, not chars: 64 two-byte chars = 128 bytes.
        let long_utf8_user: String = 'é'.to_string().repeat(64);
        assert_eq!(long_utf8_user.len(), 128);
        assert_eq!(long_utf8_user.chars().count(), 64);
        let out = temp_path("enc-long-utf8-user-out");
        let err =
            encrypt(&src, &out, &long_utf8_user, &short).expect_err("128-byte UTF-8 user password");
        assert!(matches!(err, EditError::Encrypt { .. }), "{err:?}");
        assert!(err.to_string().contains("127"), "{err}");
        assert!(!out.exists(), "no output must be written");

        let long_utf8_owner: String = 'é'.to_string().repeat(64);
        let out = temp_path("enc-long-utf8-owner-out");
        let err = encrypt(&src, &out, &short, &long_utf8_owner)
            .expect_err("128-byte UTF-8 owner password");
        assert!(matches!(err, EditError::Encrypt { .. }), "{err:?}");
        assert!(err.to_string().contains("127"), "{err}");
        assert!(!out.exists(), "no output must be written");

        // Exactly 127 bytes round-trips.
        let user127: String = 'a'.to_string().repeat(127);
        assert_eq!(user127.len(), 127);
        let owner127: String = 'b'.to_string().repeat(127);
        let enc = temp_path("enc-127-out");
        encrypt(&src, &enc, &user127, &owner127).expect("127-byte passwords encrypt");
        let dec = temp_path("dec-127-out");
        decrypt(&enc, &dec, &user127).expect("127-byte user password decrypts");
        assert_eq!(extracted_text(&dec), extracted_text(&src));
        let dec_owner = temp_path("dec-127-owner-out");
        decrypt(&enc, &dec_owner, &owner127).expect("127-byte owner password decrypts");
        assert_eq!(extracted_text(&dec_owner), extracted_text(&src));

        // 127 bytes of multi-byte UTF-8 (63 x 2 bytes + 1) also round-trips.
        let mut user127_utf8: String = 'é'.to_string().repeat(63);
        user127_utf8.push('a');
        assert_eq!(user127_utf8.len(), 127);
        let enc_utf8 = temp_path("enc-127-utf8-out");
        encrypt(&src, &enc_utf8, &user127_utf8, &short).expect("127-byte UTF-8 encrypts");
        let dec_utf8 = temp_path("dec-127-utf8-out");
        decrypt(&enc_utf8, &dec_utf8, &user127_utf8).expect("127-byte UTF-8 decrypts");
        assert_eq!(extracted_text(&dec_utf8), extracted_text(&src));

        for p in [&src, &enc, &dec, &dec_owner, &enc_utf8, &dec_utf8] {
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn winansi_bytes_maps_punctuation_repertoire() {
        // (char, WinAnsi byte) for the 0x80-0x9F repertoire; a regression to
        // `?` for any of these loses the glyph in drawn stamps/appearances.
        let cases: &[(char, u8)] = &[
            ('\u{20AC}', 0x80),
            ('\u{201A}', 0x82),
            ('\u{0192}', 0x83),
            ('\u{201E}', 0x84),
            ('\u{2026}', 0x85),
            ('\u{2020}', 0x86),
            ('\u{2021}', 0x87),
            ('\u{02C6}', 0x88),
            ('\u{2030}', 0x89),
            ('\u{0160}', 0x8A),
            ('\u{2039}', 0x8B),
            ('\u{0152}', 0x8C),
            ('\u{017D}', 0x8E),
            ('\u{2018}', 0x91),
            ('\u{2019}', 0x92),
            ('\u{201C}', 0x93),
            ('\u{201D}', 0x94),
            ('\u{2022}', 0x95),
            ('\u{2013}', 0x96),
            ('\u{2014}', 0x97),
            ('\u{02DC}', 0x98),
            ('\u{2122}', 0x99),
            ('\u{0161}', 0x9A),
            ('\u{203A}', 0x9B),
            ('\u{0153}', 0x9C),
            ('\u{017E}', 0x9E),
            ('\u{0178}', 0x9F),
        ];
        for (c, byte) in cases {
            assert_eq!(
                winansi_bytes(&c.to_string()),
                vec![*byte],
                "U+{:04X}",
                *c as u32
            );
        }
        assert_eq!(winansi_bytes("A—B"), b"A\x97B");
        assert_eq!(winansi_bytes("é"), vec![0xE9]);
        assert_eq!(winansi_bytes("中"), b"?");
    }
}
