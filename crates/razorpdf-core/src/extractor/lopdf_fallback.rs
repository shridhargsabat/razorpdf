//! Pure-Rust PDF extractor (works anywhere, no C libraries).
//!
//! Parses content-stream text operators (`BT/ET`, `Tf`, `Tm`, `Tj`, `TJ`)
//! and vector path operators (`m`, `l`, `re`, `w`), flipping all coordinates
//! to top-left origin on emission.

use anyhow::{Context, Result};
use lopdf::{
    content::{Content, Operation},
    Document, Object, ObjectId,
};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;
use std::sync::Arc;

use super::fonts::{parse_tounicode_cmap, FontDecoding};
use crate::models::{
    BBox, EmbeddedImage, FormFieldEntry, ImageCodec, PdfLinkAnnotation, PixelLayout,
    RawPageElements, TextSpan, VectorSegment,
};

/// Extract every page of a PDF into raw elements.
///
/// Page inputs are gathered sequentially (cheap borrows), then content
/// streams are decoded and walked in parallel with rayon.
pub fn extract_document(pdf: &[u8], _source_path: &str) -> Result<Vec<RawPageElements>> {
    use rayon::prelude::*;

    let doc = Document::load_mem(pdf).context("parse pdf bytes")?;
    let pages = doc.get_pages();
    let mut order: Vec<(u32, ObjectId)> = pages.into_iter().collect();
    order.sort_by_key(|(n, _)| *n);
    if order.is_empty() {
        // A corrupt catalog/trailer can parse "successfully" with zero
        // pages; succeeding with empty output would be silent data loss.
        anyhow::bail!("no pages found in document");
    }

    let mut inputs = Vec::with_capacity(order.len());
    // Field/widget object ids already harvested from page Annots, so the
    // catalog AcroForm pass only picks up widget-less orphans.
    let mut seen_annots: HashSet<ObjectId> = HashSet::new();
    for (page_index, (_, id)) in order.iter().enumerate() {
        let page_obj = doc.get_object(*id).context("page object")?;
        let page_dict = resolve_dict(&doc, page_obj).context("page dict")?;
        let (ml, mb, mr, mt) = media_box(&doc, page_dict);
        let fonts = font_map(&doc, page_dict).unwrap_or_default();
        let content_bytes = page_content(&doc, page_dict).context("page contents")?;
        let (forms, images) = collect_xobjects(&doc, page_dict, &fonts)?;
        let (links, fields, seen) = page_annotations(&doc, page_dict, ml, mt, page_index as u32);
        seen_annots.extend(seen);
        inputs.push(PageInput {
            page_index,
            origin_x: ml,
            top_y: mt,
            width: (mr - ml).max(1.0),
            height: (mt - mb).max(1.0),
            fonts,
            content_bytes,
            forms,
            images,
            links,
            form_fields: fields,
        });
    }

    // Catalog-level fields without page widgets land on page 0.
    if let Some(first) = inputs.first_mut() {
        first
            .form_fields
            .extend(orphan_acroform_fields(&doc, &seen_annots));
    }

    let mut out: Vec<RawPageElements> = inputs
        .into_par_iter()
        .map(|input| {
            let content = decode_content_guarded(&input.content_bytes)?;
            let mut state = WalkState::new(
                input.origin_x,
                input.top_y,
                input.fonts,
                input.forms,
                input.images,
            );
            for op in &content.operations {
                state.apply(op)?;
            }
            Ok(RawPageElements {
                page_index: input.page_index,
                width: input.width,
                height: input.height,
                spans: state.spans,
                vectors: state.vectors,
                image_bboxes: state.image_bboxes,
                filled_rects: state.filled_rects,
                embedded_images: state.embedded_images,
                link_annotations: input.links,
                form_fields: input.form_fields,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    out.sort_by_key(|p| p.page_index);
    Ok(out)
}

/// Owned per-page extractor inputs (all `Send` for rayon).
struct PageInput {
    page_index: usize,
    origin_x: f32,
    top_y: f32,
    width: f32,
    height: f32,
    fonts: BTreeMap<String, FontInfo>,
    content_bytes: Vec<u8>,
    forms: HashMap<String, Arc<FormXObject>>,
    images: HashMap<String, CollectedImage>,
    links: Vec<PdfLinkAnnotation>,
    form_fields: Vec<FormFieldEntry>,
}

/// Extract a single page (0-based `page_index`) from a PDF.
pub fn extract_page(pdf: &[u8], page_index: usize) -> Result<RawPageElements> {
    let pages = extract_document(pdf, "")?;
    pages
        .into_iter()
        .nth(page_index)
        .context("page index out of range")
}

/// Decode content-stream bytes under a panic guard (N8, opus-review §3).
///
/// lopdf's content parser `unwrap`s on missing inline-image keys
/// (`parser/mod.rs:672` — a crafted `BI /W 1 /H 1 /BPC 8 ID x EI` stream
/// with no `/ColorSpace` panics `Content::decode`). Extraction runs over
/// untrusted documents, so a lopdf panic must surface as a typed error,
/// never unwind through the caller. This mirrors the edit crate's
/// `decode_content_guarded` (N15) for the core decode sites.
fn decode_content_guarded(bytes: &[u8]) -> Result<Content> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| Content::decode(bytes))) {
        Ok(Ok(content)) => Ok(content),
        Ok(Err(source)) => {
            Err::<Content, lopdf::Error>(source).context("content stream failed to decode")
        }
        Err(payload) => {
            let message = if let Some(text) = payload.downcast_ref::<&str>() {
                (*text).to_string()
            } else if let Some(text) = payload.downcast_ref::<String>() {
                text.clone()
            } else {
                "unknown panic payload".to_string()
            };
            Err(anyhow::anyhow!(
                "content stream failed to decode: the PDF parser panicked: {message}"
            ))
        }
    }
}

// ---------------------------------------------------------------------------
// Page resource helpers
// ---------------------------------------------------------------------------

/// Follow a possible `Reference` to the underlying object.
fn resolve<'a>(doc: &'a Document, obj: &'a Object) -> Result<&'a Object> {
    match obj {
        Object::Reference(id) => doc.get_object(*id).context("dangling reference"),
        other => Ok(other),
    }
}

fn resolve_dict<'a>(doc: &'a Document, obj: &'a Object) -> Result<&'a lopdf::Dictionary> {
    match resolve(doc, obj)? {
        Object::Dictionary(d) => Ok(d),
        _ => anyhow::bail!("expected dictionary"),
    }
}

/// MediaBox `[l b r t]`; defaults to US Letter on malformed input.
/// Indirect references are resolved (the box itself and each element),
/// matching the edit crate's `rect_from_object`/`page_box`: generators
/// legitimately write `/MediaBox 5 0 R`, and falling back to Letter
/// there shifts every coordinate on the page.
fn media_box(doc: &Document, page: &lopdf::Dictionary) -> (f32, f32, f32, f32) {
    let fallback = (0.0, 0.0, 612.0, 792.0);
    let Some(arr) = page
        .get(b"MediaBox")
        .ok()
        .and_then(|a| resolve_chain(doc, a))
    else {
        return fallback;
    };
    let Object::Array(items) = arr else {
        return fallback;
    };
    if items.len() != 4 {
        return fallback;
    }
    let nums: Vec<f32> = items
        .iter()
        .filter_map(|item| resolve_chain(doc, item).and_then(obj_f32))
        .collect();
    if nums.len() != 4 {
        return fallback;
    }
    (nums[0], nums[1], nums[2], nums[3])
}

/// Follow a chain of `Reference`s to the underlying object, bounded so
/// a self-referential chain terminates (then `None` → caller fallback).
fn resolve_chain<'a>(doc: &'a Document, mut obj: &'a Object) -> Option<&'a Object> {
    for _ in 0..=8 {
        match obj {
            Object::Reference(id) => obj = doc.get_object(*id).ok()?,
            other => return Some(other),
        }
    }
    None
}

#[derive(Debug, Clone, Default)]
struct FontInfo {
    name: String,
    is_bold: bool,
    is_italic: bool,
    is_monospace: bool,
    decoding: FontDecoding,
}

/// Map content-stream font refs (`F1`) to font metadata + decoding.
fn font_map(doc: &Document, page: &lopdf::Dictionary) -> Result<BTreeMap<String, FontInfo>> {
    let resources = page
        .get(b"Resources")
        .map_err(|_| anyhow::anyhow!("no resources"))?;
    let resources = resolve_dict(doc, resources)?;
    font_map_from_resources(doc, resources)
}

/// Build the font map from a resource dictionary (page or Form XObject).
fn font_map_from_resources(
    doc: &Document,
    resources: &lopdf::Dictionary,
) -> Result<BTreeMap<String, FontInfo>> {
    let mut out = BTreeMap::new();
    let font_dict = resources
        .get(b"Font")
        .map_err(|_| anyhow::anyhow!("no fonts"))?;
    let font_dict = resolve_dict(doc, font_dict)?;
    for (key, val) in font_dict.iter() {
        let font_ref = String::from_utf8_lossy(key).into_owned();
        let Ok(font_obj) = resolve(doc, val) else {
            continue;
        };
        let Object::Dictionary(fd) = font_obj else {
            continue;
        };
        out.insert(font_ref, font_info(doc, fd));
    }
    Ok(out)
}

/// Metadata + decoding tables for one font dictionary.
fn font_info(doc: &Document, fd: &lopdf::Dictionary) -> FontInfo {
    let subtype = fd
        .get(b"Subtype")
        .ok()
        .map(obj_name_string)
        .unwrap_or_default();
    // Type0 fonts carry the real face in the first descendant.
    let inner: &lopdf::Dictionary = if subtype == "Type0" {
        fd.get(b"DescendantFonts")
            .ok()
            .and_then(|value| resolve(doc, value).ok())
            .and_then(|value| match value {
                Object::Array(items) => items.first().and_then(|item| resolve(doc, item).ok()),
                _ => None,
            })
            .and_then(|value| match value {
                Object::Dictionary(inner) => Some(inner),
                _ => None,
            })
            .unwrap_or(fd)
    } else {
        fd
    };
    let base = inner
        .get(b"BaseFont")
        .ok()
        .map(obj_name_string)
        .unwrap_or_default();
    let base = strip_subset_prefix(&base);
    let lower = base.to_lowercase();
    FontInfo {
        name: if base.is_empty() {
            "Unknown".to_string()
        } else {
            base
        },
        is_bold: lower.contains("bold") || lower.contains("black"),
        is_italic: lower.contains("italic") || lower.contains("oblique"),
        is_monospace: lower.contains("courier")
            || lower.contains("mono")
            || lower.contains("consolas")
            || lower.contains("menlo"),
        decoding: font_decoding(doc, fd, &subtype),
    }
}

/// Strip `ABCDEF+` subset prefixes from BaseFont names.
fn strip_subset_prefix(base: &str) -> String {
    let bytes = base.as_bytes();
    if bytes.len() > 7 && bytes[6] == b'+' && bytes[..6].iter().all(|b| b.is_ascii_uppercase()) {
        base[7..].to_string()
    } else {
        base.to_string()
    }
}

/// Build decode tables: base encoding + Differences + ToUnicode + Identity.
fn font_decoding(doc: &Document, fd: &lopdf::Dictionary, subtype: &str) -> FontDecoding {
    let mut base_name: Option<String> = None;
    let mut differences: Vec<(u8, String)> = Vec::new();
    let mut identity = false;
    if let Some(enc) = fd.get(b"Encoding").ok().and_then(|o| resolve(doc, o).ok()) {
        match enc {
            Object::Name(name) => {
                let name = String::from_utf8_lossy(name).into_owned();
                if name == "Identity-H" || name == "Identity-V" {
                    identity = true;
                } else {
                    base_name = Some(name);
                }
            }
            Object::Dictionary(dict) => {
                base_name = dict
                    .get(b"BaseEncoding")
                    .ok()
                    .and_then(|o| resolve(doc, o).ok())
                    .map(obj_name_string);
                if let Some(Object::Array(items)) = dict
                    .get(b"Differences")
                    .ok()
                    .and_then(|o| resolve(doc, o).ok())
                {
                    differences = parse_differences(items);
                }
            }
            _ => {}
        }
    }
    let mut decoding = match (subtype, base_name) {
        (_, Some(name)) => FontDecoding::with_base_encoding(&name),
        ("Type1" | "MMType1", None) => FontDecoding::with_base_encoding("Standard"),
        _ => FontDecoding::default(),
    };
    if !differences.is_empty() {
        decoding.apply_differences(&differences);
    }
    if let Some(Object::Stream(stream)) =
        fd.get(b"ToUnicode").ok().and_then(|o| resolve(doc, o).ok())
    {
        if let Ok(bytes) = stream_bytes(stream) {
            decoding.apply_tounicode(&parse_tounicode_cmap(&bytes));
        }
    }
    if identity {
        decoding.set_two_byte();
    }
    decoding
}

/// Parse a `/Differences` array into (code, glyph-name) pairs.
fn parse_differences(items: &[Object]) -> Vec<(u8, String)> {
    let mut out = Vec::new();
    let mut code: u32 = 0;
    for item in items {
        match item {
            Object::Integer(n) => code = (*n).max(0) as u32,
            Object::Name(name) => {
                if code <= 255 {
                    out.push((code as u8, String::from_utf8_lossy(name).into_owned()));
                }
                code += 1;
            }
            _ => {}
        }
    }
    out
}

/// Pre-resolved XObjects: named forms + named images (bboxes come from
/// the CTM at `Do` time; pixels ride along for supported encodings).
type XObjectMaps = (
    HashMap<String, Arc<FormXObject>>,
    HashMap<String, CollectedImage>,
);

/// Pre-resolved image XObject: dimensions always known; `pixels` present
/// only for supported codec/layout combinations (others keep bbox-only
/// placeholders so scanned-page coverage still works).
#[derive(Debug, Clone)]
struct CollectedImage {
    width: u32,
    height: u32,
    pixels: Option<ImagePixels>,
}

/// Decodable pixel payload: armor stripped, still coded per `codec`.
#[derive(Debug, Clone)]
struct ImagePixels {
    codec: ImageCodec,
    layout: PixelLayout,
    bytes: Vec<u8>,
}

/// Pre-resolve a page's XObjects: forms (ops + scoped resources + matrix)
/// and images (dimensions; bboxes come from the CTM at `Do` time).
fn collect_xobjects(
    doc: &Document,
    page: &lopdf::Dictionary,
    page_fonts: &BTreeMap<String, FontInfo>,
) -> Result<XObjectMaps> {
    let resources = page
        .get(b"Resources")
        .ok()
        .and_then(|o| resolve(doc, o).ok())
        .and_then(|o| match o {
            Object::Dictionary(d) => Some(d),
            _ => None,
        });
    let Some(resources) = resources else {
        return Ok((HashMap::new(), HashMap::new()));
    };
    collect_xobjects_in(doc, resources, page_fonts, 0, &mut HashSet::new())
}

/// Recursive XObject collection with depth cap + visited set (cycle guard).
fn collect_xobjects_in(
    doc: &Document,
    resources: &lopdf::Dictionary,
    fallback_fonts: &BTreeMap<String, FontInfo>,
    depth: u8,
    visited: &mut HashSet<ObjectId>,
) -> Result<XObjectMaps> {
    let mut forms = HashMap::new();
    let mut images = HashMap::new();
    if depth > 4 {
        return Ok((forms, images));
    }
    let xobjects = resources
        .get(b"XObject")
        .ok()
        .and_then(|o| resolve(doc, o).ok())
        .and_then(|o| match o {
            Object::Dictionary(d) => Some(d),
            _ => None,
        });
    let Some(xobjects) = xobjects else {
        return Ok((forms, images));
    };
    for (key, val) in xobjects.iter() {
        if let Object::Reference(id) = val {
            if !visited.insert(*id) {
                continue;
            }
        }
        let Ok(obj) = resolve(doc, val) else {
            continue;
        };
        let Object::Stream(stream) = obj else {
            continue;
        };
        let subtype = stream
            .dict
            .get(b"Subtype")
            .ok()
            .map(obj_name_string)
            .unwrap_or_default();
        let name = String::from_utf8_lossy(key).into_owned();
        if subtype == "Image" {
            let width = stream.dict.get(b"Width").ok().and_then(obj_u32);
            let height = stream.dict.get(b"Height").ok().and_then(obj_u32);
            if let (Some(width), Some(height)) = (width, height) {
                images.insert(
                    name,
                    CollectedImage {
                        width,
                        height,
                        pixels: collect_image_pixels(doc, stream),
                    },
                );
            }
            continue;
        }
        if subtype != "Form" {
            continue;
        }
        let matrix = stream
            .dict
            .get(b"Matrix")
            .ok()
            .map(parse_matrix_6)
            .unwrap_or([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);
        let form_resources = stream
            .dict
            .get(b"Resources")
            .ok()
            .and_then(|o| resolve(doc, o).ok())
            .and_then(|o| match o {
                Object::Dictionary(d) => Some(d),
                _ => None,
            })
            .unwrap_or(resources);
        let mut fonts = fallback_fonts.clone();
        if let Ok(own) = font_map_from_resources(doc, form_resources) {
            fonts.extend(own);
        }
        // A form that EXISTS but won't decode is data loss, not absence:
        // propagate like the page level instead of skipping silently.
        let content_bytes =
            stream_bytes(stream).with_context(|| format!("form {name} content stream"))?;
        let content = decode_content_guarded(&content_bytes)
            .with_context(|| format!("form {name} content operations"))?;
        let (nested_forms, nested_images) =
            collect_xobjects_in(doc, form_resources, &fonts, depth + 1, visited)?;
        forms.insert(
            name,
            Arc::new(FormXObject {
                matrix,
                fonts,
                ops: content.operations,
                forms: nested_forms,
                images: nested_images,
            }),
        );
    }
    Ok((forms, images))
}

/// Parse a 6-element matrix array (identity fallback per component).
fn parse_matrix_6(obj: &Object) -> [f32; 6] {
    match obj {
        Object::Array(items) if items.len() == 6 => {
            let mut m = [0.0f32; 6];
            for (i, item) in items.iter().enumerate() {
                let identity = if i == 0 || i == 3 { 1.0 } else { 0.0 };
                m[i] = obj_f32(item).unwrap_or(identity);
            }
            m
        }
        _ => [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
    }
}

fn obj_u32(obj: &Object) -> Option<u32> {
    match obj {
        Object::Integer(v) => Some((*v).max(0) as u32),
        _ => None,
    }
}

/// Decompression-bomb guards: a hostile `/FlateDecode` stream can claim
/// gigabytes from kilobytes of input. Real content streams are kilobytes;
/// 16 MiB per stream / 64 MiB concatenated is generous headroom.
const MAX_INFLATED_BYTES: usize = 16 * 1024 * 1024;
const MAX_PAGE_CONTENT_BYTES: usize = 64 * 1024 * 1024;

/// Embedded-image budget: pixel bytes clone per `Do` placement, so one
/// 200KB image × 2000 placements materialized 400MB. Past 512MiB/page the
/// placement keeps its bbox only. Generous: 512MiB of coded image bytes
/// on one page is ~170 megapixels of RGB.
const MAX_EMBEDDED_BYTES_PER_PAGE: usize = 512 * 1024 * 1024;

/// Breadth-bomb budgets: N placements x K form ops emit N*K primitives
/// (3.5KB -> 5K spans in ~20s; full-size input hangs). Past the cap the
/// page hard-errors instead of materializing millions. Generous: real
/// pages stay orders of magnitude below (tens of thousands at most).
const MAX_SPANS_PER_PAGE: usize = 200_000;
const MAX_VECTORS_PER_PAGE: usize = 500_000;
const MAX_FILLS_PER_PAGE: usize = 200_000;

/// Concatenate (and decompress when needed) a page's content streams.
fn page_content(doc: &Document, page: &lopdf::Dictionary) -> Result<Vec<u8>> {
    let contents = page.get(b"Contents").context("no contents")?;
    match resolve(doc, contents)? {
        Object::Stream(s) => stream_bytes(s),
        Object::Array(items) => {
            let mut out = Vec::new();
            for item in items {
                match resolve(doc, item)? {
                    Object::Stream(s) => {
                        let bytes = stream_bytes(s)?;
                        if out.len() + bytes.len() > MAX_PAGE_CONTENT_BYTES {
                            anyhow::bail!(
                                "page contents exceed {} bytes total",
                                MAX_PAGE_CONTENT_BYTES
                            );
                        }
                        out.extend_from_slice(&bytes);
                    }
                    _ => anyhow::bail!("contents array item is not a stream"),
                }
            }
            Ok(out)
        }
        _ => anyhow::bail!("unsupported contents type"),
    }
}

/// Raw bytes of a content stream, decoded through its full `/Filter` chain
/// in order (e.g. `[ /ASCII85Decode /FlateDecode ]` as emitted by reportlab).
fn stream_bytes(stream: &lopdf::Stream) -> Result<Vec<u8>> {
    let mut data = stream.content.clone();
    for filter in filters_of(&stream.dict) {
        match filter.as_str() {
            "FlateDecode" | "Fl" => {
                let mut decoder = flate2::read::ZlibDecoder::new(&data[..]);
                let mut buf = Vec::new();
                decoder
                    .by_ref()
                    .take(MAX_INFLATED_BYTES as u64 + 1)
                    .read_to_end(&mut buf)
                    .context("inflate content stream")?;
                if buf.len() > MAX_INFLATED_BYTES {
                    anyhow::bail!(
                        "content stream exceeds {} bytes inflated",
                        MAX_INFLATED_BYTES
                    );
                }
                data = buf;
            }
            "ASCII85Decode" | "A85" => {
                data = ascii85_decode(&data).context("ascii85 content stream")?;
            }
            other => anyhow::bail!("unsupported stream filter: {other:.64}"),
        }
    }
    Ok(data)
}

/// Filter names in decode order (`/Filter` Name or Array thereof).
fn filters_of(dict: &lopdf::Dictionary) -> Vec<String> {
    let Ok(filter) = dict.get(b"Filter") else {
        return Vec::new();
    };
    match filter {
        Object::Name(name) => vec![String::from_utf8_lossy(name).into_owned()],
        Object::Array(items) => items
            .iter()
            .filter_map(|f| match f {
                Object::Name(name) => Some(String::from_utf8_lossy(name).into_owned()),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// Max decoded pixels per image (bomb guard; 8k × 8k).
const MAX_IMAGE_PIXELS: u64 = 67_108_864;

/// Resolve an image XObject's pixel payload: armor-stripped bytes plus the
/// codec/layout needed to decode them later. `None` for unsupported
/// combinations (CCITT/JBIG2/LZW/JPX, CMYK/Indexed, predictors) — those
/// keep bbox-only placeholders.
fn collect_image_pixels(doc: &Document, stream: &lopdf::Stream) -> Option<ImagePixels> {
    let width = stream.dict.get(b"Width").ok().and_then(obj_u32)?;
    let height = stream.dict.get(b"Height").ok().and_then(obj_u32)?;
    if width == 0 || height == 0 {
        return None;
    }
    if u64::from(width) * u64::from(height) > MAX_IMAGE_PIXELS {
        return None;
    }
    // Walk the filter chain in decode order: strip ASCII armor, find the
    // one substantive codec. Anything else is unsupported.
    let mut data: Option<Vec<u8>> = None;
    let mut codec: Option<ImageCodec> = None;
    for filter in filters_of(&stream.dict) {
        let input: &[u8] = data.as_deref().unwrap_or(&stream.content);
        match filter.as_str() {
            "ASCII85Decode" | "A85" => data = Some(ascii85_decode(input).ok()?),
            "ASCIIHexDecode" | "AHx" => data = Some(asciihex_decode(input).ok()?),
            "DCTDecode" | "DCT" => {
                if codec.is_some() {
                    return None;
                }
                codec = Some(ImageCodec::Jpeg);
            }
            "FlateDecode" | "Fl" => {
                if codec.is_some() {
                    return None;
                }
                codec = Some(ImageCodec::Flate);
            }
            _ => return None,
        }
    }
    let bytes = data.unwrap_or_else(|| stream.content.clone());
    match codec {
        // JPEG carries its own colorimetry: the decoder decides the layout.
        Some(ImageCodec::Jpeg) => Some(ImagePixels {
            codec: ImageCodec::Jpeg,
            layout: PixelLayout::Rgb8,
            bytes,
        }),
        Some(ImageCodec::Flate) => Some(ImagePixels {
            codec: ImageCodec::Flate,
            layout: pixel_layout(doc, &stream.dict)?,
            bytes,
        }),
        None => Some(ImagePixels {
            codec: ImageCodec::Raw,
            layout: pixel_layout(doc, &stream.dict)?,
            bytes,
        }),
        // `codec` above only ever holds Jpeg/Flate; Raw is assigned here.
        Some(ImageCodec::Raw) => None,
    }
}

/// Resolve a Flate/Raw image's sample layout from ColorSpace + BPC.
/// Supports Device/Cal RGB+Gray and ICCBased (by component count); 8-bit,
/// plus 1-bit gray. Indexed/Separation/CMYK/Pattern → `None`.
fn pixel_layout(doc: &Document, dict: &lopdf::Dictionary) -> Option<PixelLayout> {
    let bpc = dict.get(b"BitsPerComponent").ok().and_then(obj_u32)?;
    let cs = dict.get(b"ColorSpace").ok()?;
    let cs = resolve(doc, cs).ok()?;
    let family = match cs {
        Object::Name(name) => match name.as_slice() {
            b"DeviceRGB" | b"CalRGB" => "rgb",
            b"DeviceGray" | b"CalGray" => "gray",
            _ => return None,
        },
        Object::Array(items) => match items.first() {
            Some(Object::Name(name)) if name.as_slice() == b"ICCBased" => {
                let profile = items.get(1)?;
                let profile = resolve(doc, profile).ok()?;
                let Object::Stream(stream) = profile else {
                    return None;
                };
                match stream.dict.get(b"N").ok().and_then(obj_u32)? {
                    1 => "gray",
                    3 => "rgb",
                    _ => return None,
                }
            }
            _ => return None,
        },
        _ => return None,
    };
    match (family, bpc) {
        ("rgb", 8) => Some(PixelLayout::Rgb8),
        ("gray", 8) => Some(PixelLayout::Gray8),
        ("gray", 1) => Some(PixelLayout::Gray1),
        _ => None,
    }
}

/// Decode ASCIIHex (`>` EOD marker, whitespace ignored, odd nibble padded).
fn asciihex_decode(data: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(data.len() / 2);
    let mut hi: Option<u8> = None;
    for &byte in data {
        if byte == b'>' {
            break;
        }
        if byte.is_ascii_whitespace() || byte == 0 {
            continue;
        }
        let digit = (byte as char)
            .to_digit(16)
            .context("invalid ASCIIHex byte")? as u8;
        match hi {
            None => hi = Some(digit),
            Some(h) => {
                out.push(h << 4 | digit);
                hi = None;
            }
        }
    }
    if let Some(h) = hi {
        out.push(h << 4);
    }
    Ok(out)
}

/// Decode Adobe ASCII85 (`z` short form, `y` space form omitted per PDF spec
/// — PDF uses `z` only; whitespace ignored; `<~`/`~>` markers stripped).
fn ascii85_decode(data: &[u8]) -> Result<Vec<u8>> {
    let mut input = data;
    if let Some(stripped) = input.strip_prefix(b"<~") {
        input = stripped;
    }
    if let Some(end) = input.windows(2).position(|w| w == b"~>") {
        input = &input[..end];
    }
    let mut out = Vec::with_capacity(input.len());
    let mut group: [u64; 5] = [0; 5];
    let mut len = 0usize;
    let flush = |group: &[u64; 5], len: usize, out: &mut Vec<u8>| {
        let mut value = 0u64;
        for (i, digit) in group.iter().enumerate() {
            let digit = if i < len { *digit } else { 84 };
            value = value * 85 + digit;
        }
        let bytes = (value as u32).to_be_bytes();
        let emit = if len == 5 { 4 } else { len.saturating_sub(1) };
        out.extend_from_slice(&bytes[..emit]);
    };
    for &byte in input {
        if byte.is_ascii_whitespace() || byte == 0 {
            continue;
        }
        if byte == b'z' {
            if len != 0 {
                anyhow::bail!("stray ASCII85 'z' inside group");
            }
            out.extend_from_slice(&[0, 0, 0, 0]);
            continue;
        }
        if !(b'!'..=b'u').contains(&byte) {
            anyhow::bail!("invalid ASCII85 byte: {byte:#x}");
        }
        group[len] = u64::from(byte - b'!');
        len += 1;
        if len == 5 {
            flush(&group, 5, &mut out);
            len = 0;
        }
    }
    if len == 1 {
        anyhow::bail!("dangling ASCII85 group");
    }
    if len > 0 {
        flush(&group, len, &mut out);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Content-stream walker
// ---------------------------------------------------------------------------

/// Pre-resolved Form XObject with its own resource namespace.
struct FormXObject {
    matrix: [f32; 6],
    fonts: BTreeMap<String, FontInfo>,
    ops: Vec<Operation>,
    forms: HashMap<String, Arc<FormXObject>>,
    images: HashMap<String, CollectedImage>,
}

/// Graphics state saved by `q`, restored by `Q`.
#[derive(Clone, Copy)]
struct GraphicsState {
    ctm: [f32; 6],
    line_width: f32,
}

/// Resource namespace saved across `Do` (forms have scoped resources).
struct ResourceScope {
    fonts: BTreeMap<String, FontInfo>,
    forms: HashMap<String, Arc<FormXObject>>,
    images: HashMap<String, CollectedImage>,
}

/// Max `Do` recursion depth (cycle guard on top of the visited set).
const MAX_FORM_DEPTH: u8 = 8;

/// Transform a point by a 6-element matrix (row-vector convention).
fn transform_point(m: &[f32; 6], x: f32, y: f32) -> (f32, f32) {
    (m[0] * x + m[2] * y + m[4], m[1] * x + m[3] * y + m[5])
}

/// Concatenate: CTM' = M × CTM (3×3 row-vector multiply).
fn concat_matrix(ctm: [f32; 6], m: [f32; 6]) -> [f32; 6] {
    [
        m[0] * ctm[0] + m[1] * ctm[2],
        m[0] * ctm[1] + m[1] * ctm[3],
        m[2] * ctm[0] + m[3] * ctm[2],
        m[2] * ctm[1] + m[3] * ctm[3],
        m[4] * ctm[0] + m[5] * ctm[2] + ctm[4],
        m[4] * ctm[1] + m[5] * ctm[3] + ctm[5],
    ]
}

struct WalkState {
    origin_x: f32,
    top_y: f32,
    fonts: BTreeMap<String, FontInfo>,
    font_ref: String,
    font_size: f32,
    tx: f32,
    ty: f32,
    /// Line-matrix origin: Td/T* offset from here (not from the Tj cursor).
    tlx: f32,
    tly: f32,
    leading: f32,
    line_width: f32,
    cur_x: f32,
    cur_y: f32,
    has_point: bool,
    pending_rects: Vec<[f32; 4]>,
    spans: Vec<TextSpan>,
    vectors: Vec<VectorSegment>,
    filled_rects: Vec<BBox>,
    fallback_decoding: FontDecoding,
    ctm: [f32; 6],
    tm_lin: [f32; 4],
    gstack: Vec<GraphicsState>,
    forms: HashMap<String, Arc<FormXObject>>,
    images: HashMap<String, CollectedImage>,
    scope_stack: Vec<ResourceScope>,
    image_bboxes: Vec<BBox>,
    embedded_images: Vec<EmbeddedImage>,
    embedded_bytes: usize,
}

impl WalkState {
    fn new(
        origin_x: f32,
        top_y: f32,
        fonts: BTreeMap<String, FontInfo>,
        forms: HashMap<String, Arc<FormXObject>>,
        images: HashMap<String, CollectedImage>,
    ) -> Self {
        Self {
            origin_x,
            top_y,
            fonts,
            font_ref: String::new(),
            font_size: 12.0,
            tx: 0.0,
            ty: 0.0,
            tlx: 0.0,
            tly: 0.0,
            leading: 0.0,
            line_width: 1.0,
            cur_x: 0.0,
            cur_y: 0.0,
            has_point: false,
            pending_rects: Vec::new(),
            spans: Vec::new(),
            vectors: Vec::new(),
            filled_rects: Vec::new(),
            fallback_decoding: FontDecoding::default(),
            ctm: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            tm_lin: [1.0, 0.0, 0.0, 1.0],
            gstack: Vec::new(),
            forms,
            images,
            scope_stack: Vec::new(),
            image_bboxes: Vec::new(),
            embedded_images: Vec::new(),
            embedded_bytes: 0,
        }
    }

    fn apply(&mut self, op: &lopdf::content::Operation) -> Result<()> {
        self.apply_with_depth(op, 0)
    }

    fn apply_with_depth(&mut self, op: &lopdf::content::Operation, depth: u8) -> Result<()> {
        match op.operator.as_str() {
            "BT" => {
                // BT resets the text matrix (but not the font/size).
                self.tx = 0.0;
                self.ty = 0.0;
                self.tlx = 0.0;
                self.tly = 0.0;
                self.tm_lin = [1.0, 0.0, 0.0, 1.0];
            }
            "ET" => {}
            "Tf" => {
                if op.operands.len() >= 2 {
                    self.font_ref = obj_name_string(&op.operands[0])
                        .trim_start_matches('/')
                        .to_string();
                    if let Some(size) = obj_f32(&op.operands[1]) {
                        self.font_size = size;
                        if self.leading == 0.0 {
                            self.leading = size;
                        }
                    }
                }
            }
            "Tm" => {
                if op.operands.len() >= 6 {
                    let a = obj_f32(&op.operands[0]).unwrap_or(1.0);
                    let b = obj_f32(&op.operands[1]).unwrap_or(0.0);
                    let c = obj_f32(&op.operands[2]).unwrap_or(0.0);
                    let d = obj_f32(&op.operands[3]).unwrap_or(1.0);
                    if let (Some(e), Some(f)) = (obj_f32(&op.operands[4]), obj_f32(&op.operands[5]))
                    {
                        self.tm_lin = [a, b, c, d];
                        self.tx = e;
                        self.ty = f;
                        self.tlx = e;
                        self.tly = f;
                    }
                }
            }
            "Td" => {
                if op.operands.len() >= 2 {
                    let (dx, dy) = self.transform_text_offset(
                        obj_f32(&op.operands[0]).unwrap_or(0.0),
                        obj_f32(&op.operands[1]).unwrap_or(0.0),
                    );
                    self.tlx += dx;
                    self.tly += dy;
                    self.tx = self.tlx;
                    self.ty = self.tly;
                }
            }
            "TD" => {
                if op.operands.len() >= 2 {
                    let raw_dy = obj_f32(&op.operands[1]).unwrap_or(0.0);
                    let (dx, dy) =
                        self.transform_text_offset(obj_f32(&op.operands[0]).unwrap_or(0.0), raw_dy);
                    self.tlx += dx;
                    self.tly += dy;
                    self.tx = self.tlx;
                    self.ty = self.tly;
                    self.leading = -raw_dy;
                }
            }
            "T*" => {
                let (dx, dy) = self.transform_text_offset(0.0, -self.leading);
                self.tlx += dx;
                self.tly += dy;
                self.tx = self.tlx;
                self.ty = self.tly;
            }
            "TL" => {
                if let Some(v) = op.operands.first().and_then(obj_f32) {
                    self.leading = v;
                }
            }
            "Tj" => {
                if let Some(obj) = op.operands.first() {
                    let text = self.decode_operand(obj);
                    self.emit_text(&text)?;
                }
            }
            "TJ" => {
                if let Some(Object::Array(items)) = op.operands.first() {
                    let mut text = String::new();
                    for item in items {
                        match item {
                            Object::String(_, _) => text.push_str(&self.decode_operand(item)),
                            // Large negative kerns usually separate words.
                            n if obj_f32(n).is_some_and(|k| k < -150.0)
                                && !text.ends_with(char::is_whitespace) =>
                            {
                                text.push(' ');
                            }
                            _ => {}
                        }
                    }
                    self.emit_text(&text)?;
                }
            }
            "'" => {
                self.ty -= self.leading;
                if let Some(obj) = op.operands.first() {
                    let text = self.decode_operand(obj);
                    self.emit_text(&text)?;
                }
            }
            "\"" => {
                self.ty -= self.leading;
                if op.operands.len() >= 3 {
                    let text = self.decode_operand(&op.operands[2]);
                    self.emit_text(&text)?;
                }
            }
            "q" => {
                self.gstack.push(GraphicsState {
                    ctm: self.ctm,
                    line_width: self.line_width,
                });
            }
            "Q" => {
                if let Some(saved) = self.gstack.pop() {
                    self.ctm = saved.ctm;
                    self.line_width = saved.line_width;
                }
            }
            "cm" => {
                if op.operands.len() >= 6 {
                    let mut m = [0.0f32; 6];
                    for (i, operand) in op.operands.iter().take(6).enumerate() {
                        m[i] = obj_f32(operand).unwrap_or(0.0);
                    }
                    self.ctm = concat_matrix(self.ctm, m);
                }
            }
            "Do" => {
                if depth < MAX_FORM_DEPTH {
                    if let Some(name) = op.operands.first().map(obj_name_string) {
                        self.invoke_xobject(name.trim_start_matches('/'), depth)?;
                    }
                }
            }
            "w" => {
                if let Some(v) = op.operands.first().and_then(obj_f32) {
                    self.line_width = v;
                }
            }
            "m" => {
                if op.operands.len() >= 2 {
                    self.cur_x = obj_f32(&op.operands[0]).unwrap_or(0.0);
                    self.cur_y = obj_f32(&op.operands[1]).unwrap_or(0.0);
                    self.has_point = true;
                    // A new subpath abandons pure-rect tracking (under-counts
                    // exotic mixed paths rather than leaking stale rects).
                    self.pending_rects.clear();
                }
            }
            "l" => {
                if op.operands.len() >= 2 && self.has_point {
                    let x = obj_f32(&op.operands[0]).unwrap_or(0.0);
                    let y = obj_f32(&op.operands[1]).unwrap_or(0.0);
                    self.emit_vector(self.cur_x, self.cur_y, x, y)?;
                    self.cur_x = x;
                    self.cur_y = y;
                }
            }
            "re" if op.operands.len() >= 4 => {
                let x = obj_f32(&op.operands[0]).unwrap_or(0.0);
                let y = obj_f32(&op.operands[1]).unwrap_or(0.0);
                let w = obj_f32(&op.operands[2]).unwrap_or(0.0);
                let h = obj_f32(&op.operands[3]).unwrap_or(0.0);
                // Deferred: stroke vs fill is decided by the paint op.
                self.pending_rects.push([x, y, w, h]);
            }
            "S" | "s" => {
                let rects = std::mem::take(&mut self.pending_rects);
                self.stroke_rects(&rects)?;
            }
            "f" | "F" | "f*" => {
                let rects = std::mem::take(&mut self.pending_rects);
                self.fill_rects(&rects)?;
            }
            "B" | "B*" | "b" | "b*" => {
                // Drain once, apply to both: fill must not starve stroke.
                let rects = std::mem::take(&mut self.pending_rects);
                self.fill_rects(&rects)?;
                self.stroke_rects(&rects)?;
            }
            "n" => {
                self.pending_rects.clear();
            }
            _ => {}
        }
        Ok(())
    }

    /// Text-space offset → user-space offset through the Tm linear part.
    fn transform_text_offset(&self, dx: f32, dy: f32) -> (f32, f32) {
        let [a, b, c, d] = self.tm_lin;
        (a * dx + c * dy, b * dx + d * dy)
    }

    /// Effective font size: Tf × |CTM × Tm × x-axis| (exact under any mix
    /// of text scaling and CTM transforms; 1.0 scale when both identity).
    fn effective_scale(&self) -> f32 {
        let [a, b, _, _] = self.tm_lin;
        let rx = self.ctm[0] * a + self.ctm[2] * b;
        let ry = self.ctm[1] * a + self.ctm[3] * b;
        rx.hypot(ry).max(0.001)
    }

    /// Execute a Form XObject (scoped resources + matrix) or record an image.
    fn invoke_xobject(&mut self, name: &str, depth: u8) -> Result<()> {
        // Clone the payload up front: one bytes copy per placement, and no
        // borrow held across the output pushes below.
        let hit = self
            .images
            .get(name)
            .map(|c| (c.width, c.height, c.pixels.clone()));
        if let Some((width, height, pixels)) = hit {
            // Images render into the unit square mapped by the CTM.
            let (x0, y0) = transform_point(&self.ctm, 0.0, 0.0);
            let (x1, y1) = transform_point(&self.ctm, 1.0, 1.0);
            let (lx, hx) = (x0.min(x1), x0.max(x1));
            let (ly, hy) = (y0.min(y1), y0.max(y1));
            let bbox = BBox::new(
                lx - self.origin_x,
                self.top_y - hy,
                hx - self.origin_x,
                self.top_y - ly,
            );
            self.image_bboxes.push(bbox);
            if let Some(pixels) = pixels {
                // Budget: pixel bytes clone once per placement, so N
                // placements of one image cost N copies. Past the cap the
                // placement keeps its bbox only (same fallback as
                // unsupported encodings).
                if self.embedded_bytes + pixels.bytes.len() <= MAX_EMBEDDED_BYTES_PER_PAGE {
                    self.embedded_bytes += pixels.bytes.len();
                    self.embedded_images.push(EmbeddedImage {
                        bbox,
                        width,
                        height,
                        codec: pixels.codec,
                        layout: pixels.layout,
                        bytes: pixels.bytes,
                    });
                }
            }
            return Ok(());
        }
        let form = self.forms.get(name).cloned();
        let Some(form) = form else {
            return Ok(());
        };
        self.scope_stack.push(ResourceScope {
            fonts: std::mem::take(&mut self.fonts),
            forms: std::mem::take(&mut self.forms),
            images: std::mem::take(&mut self.images),
        });
        self.fonts.clone_from(&form.fonts);
        self.forms.clone_from(&form.forms);
        self.images.clone_from(&form.images);
        let saved_ctm = self.ctm;
        self.ctm = concat_matrix(self.ctm, form.matrix);
        for op in &form.ops {
            self.apply_with_depth(op, depth + 1)?;
        }
        self.ctm = saved_ctm;
        if let Some(scope) = self.scope_stack.pop() {
            self.fonts = scope.fonts;
            self.forms = scope.forms;
            self.images = scope.images;
        }
        Ok(())
    }

    /// Decode a text-showing operand through the current font (NFKC-normalized).
    fn decode_operand(&self, obj: &Object) -> String {
        let bytes = obj_text_bytes(obj);
        if bytes.is_empty() {
            return String::new();
        }
        self.fonts
            .get(&self.font_ref)
            .map(|info| &info.decoding)
            .unwrap_or(&self.fallback_decoding)
            .decode(&bytes)
    }

    fn emit_text(&mut self, text: &str) -> Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        // Borrow font metadata: cloning FontInfo per span copies its whole
        // decoding tables (HashMap + 256-entry byte map).
        let font_name: String;
        let (is_bold, is_italic, is_monospace): (bool, bool, bool);
        match self.fonts.get(&self.font_ref) {
            Some(info) => {
                font_name = if info.name.is_empty() {
                    "Unknown".to_string()
                } else {
                    info.name.clone()
                };
                is_bold = info.is_bold;
                is_italic = info.is_italic;
                is_monospace = info.is_monospace;
            }
            None => {
                font_name = "Unknown".to_string();
                is_bold = false;
                is_italic = false;
                is_monospace = false;
            }
        };
        let w = estimate_width(text, self.font_size);
        let h = self.font_size;
        // Text-space run/rise through Tm, then CTM, then flip + union.
        let [a, b, c, d] = self.tm_lin;
        let (mut lx, mut ly) = (f32::INFINITY, f32::INFINITY);
        let (mut hx, mut hy) = (f32::NEG_INFINITY, f32::NEG_INFINITY);
        for (ox, oy) in [
            (0.0, 0.0),
            (a * w, b * w),
            (c * h, d * h),
            (a * w + c * h, b * w + d * h),
        ] {
            let (ux, uy) = transform_point(&self.ctm, self.tx + ox, self.ty + oy);
            lx = lx.min(ux);
            ly = ly.min(uy);
            hx = hx.max(ux);
            hy = hy.max(uy);
        }
        let bbox = BBox::new(
            lx - self.origin_x,
            self.top_y - hy,
            hx - self.origin_x,
            self.top_y - ly,
        );
        if self.spans.len() >= MAX_SPANS_PER_PAGE {
            anyhow::bail!("span budget exceeded: more than {MAX_SPANS_PER_PAGE} spans on one page");
        }
        self.spans.push(TextSpan {
            text: text.to_string(),
            bbox,
            font_name,
            font_size: self.font_size * self.effective_scale(),
            is_bold,
            is_italic,
            is_monospace,
        });
        // Advance along the run direction for subsequent Tj in the block.
        self.tx += a * w;
        self.ty += b * w;
        Ok(())
    }

    fn emit_vector(&mut self, x0: f32, y0: f32, x1: f32, y1: f32) -> Result<()> {
        let (ax, ay) = transform_point(&self.ctm, x0, y0);
        let (bx, by) = transform_point(&self.ctm, x1, y1);
        let (lx, hx) = (ax.min(bx), ax.max(bx));
        let (ly, hy) = (ay.min(by), ay.max(by));
        if self.vectors.len() >= MAX_VECTORS_PER_PAGE {
            anyhow::bail!(
                "vector budget exceeded: more than {MAX_VECTORS_PER_PAGE} vectors on one page"
            );
        }
        self.vectors.push(VectorSegment {
            x0: lx - self.origin_x,
            y0: self.top_y - hy,
            x1: hx - self.origin_x,
            y1: self.top_y - ly,
            stroke_width: self.line_width,
        });
        Ok(())
    }

    /// Stroke the given `re` rects as 4 segments each.
    fn stroke_rects(&mut self, rects: &[[f32; 4]]) -> Result<()> {
        for &[x, y, w, h] in rects {
            self.emit_vector(x, y, x + w, y)?;
            self.emit_vector(x + w, y, x + w, y + h)?;
            self.emit_vector(x + w, y + h, x, y + h)?;
            self.emit_vector(x, y + h, x, y)?;
        }
        Ok(())
    }

    /// Record the given `re` rects as filled bboxes (CTM-transformed).
    fn fill_rects(&mut self, rects: &[[f32; 4]]) -> Result<()> {
        for &[x, y, w, h] in rects {
            let (ax, ay) = transform_point(&self.ctm, x, y);
            let (bx, by) = transform_point(&self.ctm, x + w, y + h);
            let (lx, hx) = (ax.min(bx), ax.max(bx));
            let (ly, hy) = (ay.min(by), ay.max(by));
            if hx - lx < 0.5 || hy - ly < 0.5 {
                continue; // degenerate sliver, not a shaded cell
            }
            if self.filled_rects.len() >= MAX_FILLS_PER_PAGE {
                anyhow::bail!(
                    "fill budget exceeded: more than {MAX_FILLS_PER_PAGE} fills on one page"
                );
            }
            self.filled_rects.push(BBox::new(
                lx - self.origin_x,
                self.top_y - hy,
                hx - self.origin_x,
                self.top_y - ly,
            ));
        }
        Ok(())
    }
}

/// Average-advance width estimate: `0.55 * size` per char.
fn estimate_width(text: &str, size: f32) -> f32 {
    text.chars().count() as f32 * size * 0.55
}

fn obj_f32(obj: &Object) -> Option<f32> {
    match obj {
        Object::Integer(v) => Some(*v as f32),
        Object::Real(v) => Some(*v),
        _ => None,
    }
}

/// Raw bytes of a text-showing operand.
fn obj_text_bytes(obj: &Object) -> Vec<u8> {
    match obj {
        Object::String(bytes, _) => bytes.clone(),
        Object::Name(bytes) => bytes.clone(),
        _ => Vec::new(),
    }
}

/// Decode a name operand (font refs, BaseFont) to a Rust string.
fn obj_name_string(obj: &Object) -> String {
    match obj {
        Object::Name(bytes) => String::from_utf8_lossy(bytes).into_owned(),
        Object::String(bytes, _) => String::from_utf8_lossy(bytes).into_owned(),
        _ => String::new(),
    }
}

// ---------------------------------------------------------------------------
// Link annotations + AcroForm fields
// ---------------------------------------------------------------------------

/// Cap on annotations scanned per page (hostile PDFs pack thousands).
const MAX_ANNOTS_PER_PAGE: usize = 10_000;
/// Cap on AcroForm fields scanned per document.
const MAX_ACROFORM_FIELDS: usize = 50_000;

/// Decode a PDF text string: UTF-16BE with BOM, else lossy bytes.
fn text_string(bytes: &[u8]) -> String {
    if bytes.len() >= 2 && bytes[0] == 0xFE && bytes[1] == 0xFF {
        let units: Vec<u16> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_be_bytes(*c))
            .collect();
        char::decode_utf16(units)
            .map(|r| r.unwrap_or('\u{FFFD}'))
            .collect()
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    }
}

/// `/Rect` array → top-left-origin bbox (`None` when malformed).
fn annot_bbox(rect: &Object, origin_x: f32, top_y: f32) -> Option<BBox> {
    let Object::Array(items) = rect else {
        return None;
    };
    if items.len() != 4 {
        return None;
    }
    let nums: Vec<f32> = items.iter().map(obj_f32).collect::<Option<Vec<_>>>()?;
    let (x0, y0, x1, y1) = (nums[0], nums[1], nums[2], nums[3]);
    Some(BBox::new(
        x0.min(x1) - origin_x,
        top_y - y0.max(y1),
        x0.max(x1) - origin_x,
        top_y - y0.min(y1),
    ))
}

/// Field value → display string (`/V` text, name, boolean, or number).
fn field_value_string(doc: &Document, obj: &Object) -> String {
    let obj = resolve(doc, obj).unwrap_or(obj);
    match obj {
        Object::String(bytes, _) => text_string(bytes),
        Object::Name(bytes) => String::from_utf8_lossy(bytes).into_owned(),
        Object::Boolean(b) => b.to_string(),
        Object::Integer(i) => i.to_string(),
        Object::Real(f) => format!("{f}"),
        _ => String::new(),
    }
}

/// Inheritable field attributes gathered up the `/Parent` chain.
struct FieldAttrs {
    name: String,
    field_type: String,
    value: String,
    seen: Vec<ObjectId>,
}

/// Gather `/FT`, dotted `/T` name, and `/V` from a widget/field dict,
/// ascending `/Parent` (depth-capped). For buttons the appearance state
/// (`/AS`) wins over `/V`, per the spec.
fn field_attributes(
    doc: &Document,
    dict: &lopdf::Dictionary,
    start: Option<ObjectId>,
) -> FieldAttrs {
    let mut attrs = FieldAttrs {
        name: String::new(),
        field_type: String::new(),
        value: String::new(),
        seen: Vec::new(),
    };
    if let Some(id) = start {
        attrs.seen.push(id);
    }
    let mut name_parts: Vec<String> = Vec::new();
    let mut appearance = String::new();
    let mut current: Option<&lopdf::Dictionary> = Some(dict);
    for _ in 0..8 {
        let Some(d) = current else { break };
        if attrs.field_type.is_empty() {
            attrs.field_type = d.get(b"FT").ok().map(obj_name_string).unwrap_or_default();
        }
        if let Ok(Object::String(bytes, _)) = d.get(b"T") {
            name_parts.push(text_string(bytes));
        }
        if attrs.value.is_empty() {
            if let Ok(v) = d.get(b"V") {
                if !matches!(v, Object::Null) {
                    attrs.value = field_value_string(doc, v);
                }
            }
        }
        if appearance.is_empty() {
            appearance = d.get(b"AS").ok().map(obj_name_string).unwrap_or_default();
        }
        let parent = d.get(b"Parent").ok().and_then(|p| match p {
            Object::Reference(id) => Some(*id),
            _ => None,
        });
        match parent {
            Some(id) => {
                attrs.seen.push(id);
                current = doc.get_object(id).ok().and_then(|o| match o {
                    Object::Dictionary(d) => Some(d),
                    _ => None,
                });
            }
            None => break,
        }
    }
    name_parts.reverse();
    attrs.name = name_parts.join(".");
    if attrs.field_type == "Btn" && !appearance.is_empty() {
        attrs.value = appearance;
    }
    attrs
}

/// Parse one `/Link` annotation dict into a hyperlink (or `None` when it
/// carries no usable `/URI`).
fn parse_link_annotation(
    doc: &Document,
    dict: &lopdf::Dictionary,
    origin_x: f32,
    top_y: f32,
) -> Option<PdfLinkAnnotation> {
    let bbox = annot_bbox(dict.get(b"Rect").ok()?, origin_x, top_y)?;
    let action = dict.get(b"A").ok().and_then(|a| resolve(doc, a).ok())?;
    let Object::Dictionary(action) = action else {
        return None;
    };
    let uri = match action.get(b"URI").ok()? {
        Object::String(bytes, _) => text_string(bytes),
        _ => return None,
    };
    if uri.is_empty() {
        return None;
    }
    Some(PdfLinkAnnotation { bbox, uri })
}

/// Collect one page's `/Annots`: hyperlinks plus form widgets (merged or
/// parented). Returns links, fields, and harvested object ids for the
/// catalog orphan pass.
fn page_annotations(
    doc: &Document,
    page_dict: &lopdf::Dictionary,
    origin_x: f32,
    top_y: f32,
    page: u32,
) -> (
    Vec<PdfLinkAnnotation>,
    Vec<FormFieldEntry>,
    HashSet<ObjectId>,
) {
    let mut links = Vec::new();
    let mut fields = Vec::new();
    let mut seen = HashSet::new();
    let annots = page_dict.get(b"Annots").ok().and_then(|o| match o {
        Object::Array(items) => Some(items),
        _ => None,
    });
    let Some(annots) = annots else {
        return (links, fields, seen);
    };
    for annot in annots.iter().take(MAX_ANNOTS_PER_PAGE) {
        let id = match annot {
            Object::Reference(id) => Some(*id),
            _ => None,
        };
        let dict = resolve(doc, annot).ok().and_then(|o| match o {
            Object::Dictionary(d) => Some(d),
            _ => None,
        });
        let Some(dict) = dict else { continue };
        let subtype = dict
            .get(b"Subtype")
            .ok()
            .map(obj_name_string)
            .unwrap_or_default();
        if subtype == "Link" {
            if let Some(link) = parse_link_annotation(doc, dict, origin_x, top_y) {
                links.push(link);
            }
            continue;
        }
        if subtype != "Widget" {
            continue;
        }
        let attrs = field_attributes(doc, dict, id);
        if attrs.field_type.is_empty() {
            continue; // plain widget, not a form field
        }
        let bbox = dict
            .get(b"Rect")
            .ok()
            .and_then(|r| annot_bbox(r, origin_x, top_y))
            .unwrap_or_else(|| BBox::new(0.0, 0.0, 0.0, 0.0));
        seen.extend(attrs.seen);
        fields.push(FormFieldEntry {
            name: attrs.name,
            value: attrs.value,
            field_type: attrs.field_type,
            bbox,
            page,
        });
    }
    (links, fields, seen)
}

/// Catalog `/AcroForm /Fields` without page widgets (value-only state).
/// Skipped ids were already harvested from page Annots.
fn orphan_acroform_fields(doc: &Document, seen: &HashSet<ObjectId>) -> Vec<FormFieldEntry> {
    let mut out = Vec::new();
    let catalog = doc
        .trailer
        .get(b"Root")
        .ok()
        .and_then(|r| resolve(doc, r).ok())
        .and_then(|o| match o {
            Object::Dictionary(d) => Some(d),
            _ => None,
        });
    let Some(catalog) = catalog else {
        return out;
    };
    let acro = catalog
        .get(b"AcroForm")
        .ok()
        .and_then(|a| resolve(doc, a).ok())
        .and_then(|o| match o {
            Object::Dictionary(d) => Some(d),
            _ => None,
        });
    let Some(acro) = acro else {
        return out;
    };
    let fields = acro.get(b"Fields").ok().and_then(|f| match f {
        Object::Array(items) => Some(items),
        _ => None,
    });
    let Some(fields) = fields else {
        return out;
    };
    for item in fields.iter().take(MAX_ACROFORM_FIELDS) {
        let id = match item {
            Object::Reference(id) => *id,
            _ => continue,
        };
        if seen.contains(&id) {
            continue;
        }
        let dict = doc.get_object(id).ok().and_then(|o| match o {
            Object::Dictionary(d) => Some(d),
            _ => None,
        });
        let Some(dict) = dict else { continue };
        // Widgets without a page Annots entry cannot be placed; value-only
        // field dicts land on page 0 with a degenerate bbox.
        if dict.get(b"Subtype").ok().map(obj_name_string).as_deref() == Some("Widget") {
            continue;
        }
        let attrs = field_attributes(doc, dict, Some(id));
        if attrs.name.is_empty() && attrs.value.is_empty() {
            continue;
        }
        out.push(FormFieldEntry {
            name: attrs.name,
            value: attrs.value,
            field_type: attrs.field_type,
            bbox: BBox::new(0.0, 0.0, 0.0, 0.0),
            page: 0,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_fixtures;

    /// Gate 1: all four synthetic PDFs extract accurate coordinates.
    #[test]
    fn extracts_single_col_clean() {
        let pdf = test_fixtures::single_col_clean_pdf();
        let pages = extract_document(&pdf, "single_col_clean.pdf").expect("extract");
        assert_eq!(pages.len(), 1);
        let p = &pages[0];
        assert!((p.width - 612.0).abs() < 1e-3);
        assert!((p.height - 792.0).abs() < 1e-3);
        assert_eq!(p.spans.len(), 17, "span count");
        assert!(p.vectors.is_empty());

        let title = &p.spans[0];
        assert_eq!(title.text, "RazorPDF Benchmark Document");
        assert!((title.font_size - 20.0).abs() < 1e-3);
        assert!(title.is_bold);
        assert!((title.bbox.x0 - 72.0).abs() < 0.05);
        assert!((title.bbox.y0 - 72.0).abs() < 0.05);
        assert!((title.bbox.height() - 20.0).abs() < 0.05);
    }

    #[test]
    fn extracts_two_col_academic() {
        let pdf = test_fixtures::two_col_academic_pdf();
        let p = extract_page(&pdf, 0).expect("extract");
        assert_eq!(p.spans.len(), 33);
        assert!(p.vectors.is_empty());

        let left = p
            .spans
            .iter()
            .filter(|s| s.text.starts_with("Left line"))
            .count();
        let right = p
            .spans
            .iter()
            .filter(|s| s.text.starts_with("Right line"))
            .count();
        assert_eq!(left, 16);
        assert_eq!(right, 16);

        let l0 = p
            .spans
            .iter()
            .find(|s| s.text == "Left line 00 abcdef")
            .unwrap();
        let r0 = p
            .spans
            .iter()
            .find(|s| s.text == "Right line 00 ghijkl")
            .unwrap();
        assert!((l0.bbox.x0 - 72.0).abs() < 0.05);
        assert!((r0.bbox.x0 - 330.0).abs() < 0.05);
        assert!((l0.bbox.y0 - r0.bbox.y0).abs() < 0.05, "same row");
        // Column gutter survives width estimation.
        assert!(l0.bbox.x1 < r0.bbox.x0, "gutter must be non-empty");
    }

    #[test]
    fn extracts_bordered_table() {
        let pdf = test_fixtures::bordered_table_pdf();
        let p = extract_page(&pdf, 0).expect("extract");
        assert_eq!(p.spans.len(), 13, "title + 3 header + 9 cells");
        assert_eq!(p.vectors.len(), 9, "5H + 4V grid lines");

        assert!(p.spans.iter().any(|s| s.text == "Apples"));
        assert!(p.spans.iter().any(|s| s.text == "3.10"));

        let h_count = p
            .vectors
            .iter()
            .filter(|v| (v.y1 - v.y0).abs() < 1.5)
            .count();
        let v_count = p
            .vectors
            .iter()
            .filter(|v| (v.x1 - v.x0).abs() < 1.5)
            .count();
        assert_eq!(h_count, 5);
        assert_eq!(v_count, 4);
    }

    #[test]
    fn extracts_messy_overlap_table() {
        let pdf = test_fixtures::messy_overlap_table_pdf();
        let p = extract_page(&pdf, 0).expect("extract");
        assert_eq!(p.spans.len(), 33, "title + 2 para + 30 stacked islands");
        assert!(p.vectors.is_empty());

        // Every island text appears exactly twice (stacked double-strike).
        for r in 0..5 {
            for text in [
                format!("Item{r}"),
                format!("{} pcs", r + 1),
                format!("{}.99", (r + 1) * 7),
            ] {
                let hits: Vec<&TextSpan> = p.spans.iter().filter(|s| s.text == text).collect();
                assert_eq!(hits.len(), 2, "{text} must be double-struck");
                assert!(
                    hits[0].bbox.overlap(&hits[1].bbox) > 0.9,
                    "{text} layers must heavily overlap"
                );
            }
        }
    }

    #[test]
    fn ascii85_round_trip_vectors() {
        // "Hello" per the Adobe reference example framing.
        assert_eq!(ascii85_decode(b"87cURDZ").unwrap(), b"Hello");
        assert_eq!(ascii85_decode(b"z").unwrap(), vec![0, 0, 0, 0]);
        assert_eq!(ascii85_decode(b"<~87cURDZ~>").unwrap(), b"Hello");
        assert!(ascii85_decode(b"v").is_err()); // dangling 1-char group
        assert!(ascii85_decode(b"\x01").is_err());
    }

    #[test]
    fn extracts_tounicode_font() {
        let pdf = test_fixtures::tounicode_font_pdf();
        let p = extract_page(&pdf, 0).expect("extract");
        assert_eq!(p.spans.len(), 2);
        // 0x02 via Differences + ToUnicode (U+FB01, NFKC → "fi").
        assert_eq!(p.spans[0].text, "figures");
        // 0x13 via Differences + AGL alone (U+FB02, NFKC → "fl").
        assert_eq!(p.spans[1].text, "aflow");
    }

    #[test]
    fn matrix_concat_orders_transforms() {
        let id = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
        let scale2 = [2.0, 0.0, 0.0, 2.0, 0.0, 0.0];
        let shift = [1.0, 0.0, 0.0, 1.0, 10.0, 0.0];
        assert_eq!(concat_matrix(id, scale2), scale2);
        // cm scale, then cm translate: the shift applies in scaled space.
        let both = concat_matrix(concat_matrix(id, scale2), shift);
        assert_eq!(both, [2.0, 0.0, 0.0, 2.0, 20.0, 0.0]);
        assert_eq!(transform_point(&both, 5.0, 5.0), (30.0, 10.0));
    }

    #[test]
    fn matrix_parse_falls_back_to_identity() {
        assert_eq!(
            parse_matrix_6(&Object::Array(vec![
                Object::Integer(2),
                Object::Integer(0),
                Object::Integer(0),
                Object::Integer(2),
                Object::Integer(5),
                Object::Integer(6),
            ])),
            [2.0, 0.0, 0.0, 2.0, 5.0, 6.0]
        );
        assert_eq!(
            parse_matrix_6(&Object::Name(b"nope".to_vec())),
            [1.0, 0.0, 0.0, 1.0, 0.0, 0.0]
        );
    }

    #[test]
    fn extracts_xobject_form() {
        let pdf = test_fixtures::xobject_form_pdf();
        let p = extract_page(&pdf, 0).expect("extract");
        assert_eq!(p.spans.len(), 3);

        let direct = &p.spans[0];
        assert_eq!(direct.text, "Direct text");
        assert!((direct.bbox.x0 - 72.0).abs() < 0.05);
        assert!((direct.bbox.y0 - 100.0).abs() < 0.05);

        // Form text at form-space (10,700) + cm translate (100,50).
        let form = p.spans.iter().find(|s| s.text == "Form text").unwrap();
        assert!((form.bbox.x0 - 110.0).abs() < 0.05);
        assert!((form.bbox.y0 - 31.0).abs() < 0.05);

        // Rotated span: corners (300,400)..(289,424.2) in user space.
        let spun = p.spans.iter().find(|s| s.text == "Spun").unwrap();
        assert!((spun.bbox.x0 - 289.0).abs() < 0.1);
        assert!((spun.bbox.y0 - 367.8).abs() < 0.1);

        // Image unit square through scale(10) + translate(72,500).
        assert_eq!(p.image_bboxes.len(), 1);
        let img = &p.image_bboxes[0];
        assert!((img.x0 - 72.0).abs() < 0.05);
        assert!((img.y0 - 282.0).abs() < 0.05);
        assert!((img.x1 - 82.0).abs() < 0.05);
        assert!((img.y1 - 292.0).abs() < 0.05);
    }

    #[test]
    fn extracts_td_relative_lines_without_drift() {
        let pdf = test_fixtures::td_relative_pdf();
        let p = extract_page(&pdf, 0).expect("extract");
        assert_eq!(p.spans.len(), 4);
        for span in &p.spans {
            assert!((span.bbox.x0 - 72.0).abs() < 0.05, "{:?}", span.text);
        }
        assert!((p.spans[0].bbox.y0 - 101.0).abs() < 0.05);
        assert!((p.spans[1].bbox.y0 - 113.0).abs() < 0.05);
        assert!((p.spans[2].bbox.y0 - 181.0).abs() < 0.05);
        assert!((p.spans[3].bbox.y0 - 193.0).abs() < 0.05);
    }

    #[test]
    fn extracts_rect_strokes_and_fills() {
        let pdf = test_fixtures::fill_stroke_pdf();
        let p = extract_page(&pdf, 0).expect("extract");
        assert_eq!(p.vectors.len(), 8);
        assert_eq!(p.filled_rects.len(), 2);
        assert!((p.filled_rects[0].x0 - 200.0).abs() < 0.05);
        assert!((p.filled_rects[0].y0 - 142.0).abs() < 0.05);
        assert!((p.filled_rects[1].x0 - 330.0).abs() < 0.05);
        assert!((p.filled_rects[1].y1 - 192.0).abs() < 0.05);
    }

    #[test]
    fn extracts_embedded_image_pixels() {
        let pdf = test_fixtures::image_pixels_pdf();
        let p = extract_page(&pdf, 0).expect("extract");
        assert_eq!(p.image_bboxes.len(), 4);
        assert_eq!(p.embedded_images.len(), 3);
        let rgb = &p.embedded_images[0];
        assert_eq!((rgb.width, rgb.height), (4, 2));
        assert_eq!(rgb.codec, ImageCodec::Flate);
        assert_eq!(rgb.layout, PixelLayout::Rgb8);
        assert!((rgb.bbox.x0 - 72.0).abs() < 0.01);
        assert!((rgb.bbox.y0 - 342.0).abs() < 0.01);
        assert!((rgb.bbox.x1 - 172.0).abs() < 0.01);
        assert!((rgb.bbox.y1 - 392.0).abs() < 0.01);
        let jpeg = &p.embedded_images[1];
        assert_eq!((jpeg.width, jpeg.height), (4, 4));
        assert_eq!(jpeg.codec, ImageCodec::Jpeg);
        let gray = &p.embedded_images[2];
        assert_eq!(gray.codec, ImageCodec::Raw);
        assert_eq!(gray.layout, PixelLayout::Gray8);
        assert_eq!(gray.bytes, vec![0u8, 85, 170, 255]);
    }

    #[test]
    fn asciihex_decode_basics() {
        assert_eq!(asciihex_decode(b"48656c6c6f>").unwrap(), b"Hello");
        assert_eq!(asciihex_decode(b"61 62>").unwrap(), b"ab");
        assert_eq!(asciihex_decode(b"6>").unwrap(), b"`"); // odd nibble pads low
        assert!(asciihex_decode(b"zz>").is_err());
    }

    #[test]
    fn extracts_link_uri_annotations() {
        let pdf = test_fixtures::annotated_form_pdf();
        let p = extract_page(&pdf, 0).expect("extract");
        assert_eq!(p.link_annotations.len(), 1);
        let link = &p.link_annotations[0];
        assert_eq!(link.uri, "https://example.com/docs");
        assert!((link.bbox.x0 - 72.0).abs() < 0.01);
        assert!((link.bbox.y0 - 100.0).abs() < 0.01);
        assert!((link.bbox.x1 - 170.0).abs() < 0.01);
        assert!((link.bbox.y1 - 111.0).abs() < 0.01);
    }

    /// N10 fixture: single-col PDF whose `/MediaBox` is indirect —
    /// either the whole `[0 0 595 842]` array is a referenced object
    /// (`/MediaBox 5 0 R`), or the array is direct but each element is
    /// a reference. Core must resolve both to the same 595×842 (A4)
    /// box the edit crate's `page_box`/`rect_from_object` resolves,
    /// not fall back to Letter (612×792), which shifts every span
    /// by 50 pt in y.
    fn pdf_with_indirect_mediabox(elements_indirect: bool) -> Vec<u8> {
        let bytes = test_fixtures::single_col_clean_pdf();
        let mut doc = Document::load_mem(&bytes).expect("reload fixture");
        let page_id = *doc.get_pages().get(&1).expect("page 1");
        let mediabox = if elements_indirect {
            let items: Vec<Object> = [0_i64, 0, 595, 842]
                .into_iter()
                .map(|v| Object::Reference(doc.add_object(Object::Integer(v))))
                .collect();
            Object::Array(items)
        } else {
            let arr = Object::Array(
                [0_i64, 0, 595, 842]
                    .into_iter()
                    .map(Object::Integer)
                    .collect(),
            );
            Object::Reference(doc.add_object(arr))
        };
        if let Ok(Object::Dictionary(page)) = doc.get_object_mut(page_id) {
            page.set("MediaBox", mediabox);
        }
        let mut buf = Vec::new();
        doc.save_to(&mut buf).expect("fixture pdf serialize");
        buf
    }

    #[test]
    fn indirect_mediabox_array_resolves() {
        let pdf = pdf_with_indirect_mediabox(false);
        let p = extract_page(&pdf, 0).expect("extract");
        // Non-vacuous: spans extracted, and box is the indirect A4 one.
        assert!(!p.spans.is_empty(), "span count must be non-empty");
        assert!((p.width - 595.0).abs() < 1e-3, "width {}", p.width);
        assert!((p.height - 842.0).abs() < 1e-3, "height {}", p.height);
        // Title authored at PDF y=700 with a 20pt span: top-left y0 is
        // 842 - 720 = 122 under the resolved box, 72 under Letter.
        let title = &p.spans[0];
        assert_eq!(title.text, "RazorPDF Benchmark Document");
        assert!(
            (title.bbox.y0 - 122.0).abs() < 0.05,
            "title y0 {} != 122 (resolved-box y)",
            title.bbox.y0
        );
    }

    #[test]
    fn indirect_mediabox_elements_resolve() {
        let pdf = pdf_with_indirect_mediabox(true);
        let p = extract_page(&pdf, 0).expect("extract");
        assert!(!p.spans.is_empty(), "span count must be non-empty");
        assert!((p.width - 595.0).abs() < 1e-3, "width {}", p.width);
        assert!((p.height - 842.0).abs() < 1e-3, "height {}", p.height);
        let title = &p.spans[0];
        assert_eq!(title.text, "RazorPDF Benchmark Document");
        assert!(
            (title.bbox.y0 - 122.0).abs() < 0.05,
            "title y0 {} != 122 (resolved-box y)",
            title.bbox.y0
        );
    }

    #[test]
    fn extracts_acroform_field_values() {
        let pdf = test_fixtures::annotated_form_pdf();
        let p = extract_page(&pdf, 0).expect("extract");
        assert_eq!(p.form_fields.len(), 3);
        let tx = &p.form_fields[0];
        assert_eq!(
            (tx.name.as_str(), tx.field_type.as_str()),
            ("FullName", "Tx")
        );
        assert_eq!(tx.value, "Ada Lovelace");
        assert!((tx.bbox.y0 - 154.0).abs() < 0.01);
        let btn = &p.form_fields[1];
        assert_eq!(
            (btn.name.as_str(), btn.field_type.as_str()),
            ("Subscribe", "Btn")
        );
        assert_eq!(btn.value, "Yes");
        let orphan = &p.form_fields[2];
        assert_eq!(orphan.name, "HiddenNote");
        assert_eq!(orphan.value, "secret");
    }

    /// N8 (opus-review §3): a crafted inline image with NO colour space
    /// (`BI /W 1 /H 1 /BPC 8 ID x EI`) makes lopdf `unwrap` the missing
    /// `/ColorSpace` key inside `Content::decode`. Core extraction must
    /// turn that panic into a typed error, at BOTH decode sites (page
    /// content in `extract_document`, Form XObject content in
    /// `collect_xobjects_in`) — the edit crate got this guard as N15,
    /// core did not.
    const CRAFTED_INLINE_IMAGE: &[u8] = b"q BI /W 1 /H 1 /BPC 8 ID x EI Q\n";

    fn assert_crafted_bytes_present(pdf: &[u8], site: &str) {
        // Non-vacuous: the mutated fixture really carries the crafted
        // bytes (streams are saved unfiltered after the Filter removal).
        let text = String::from_utf8_lossy(pdf);
        assert!(
            text.contains("BI /W 1 /H 1 /BPC 8"),
            "N8: {site} fixture must contain the crafted inline image"
        );
    }

    fn assert_decode_typed_error(err: &anyhow::Error, site: &str) {
        let msg = format!("{err:?}");
        assert!(
            msg.contains("content stream failed to decode"),
            "N8: {site} error must say the content stream failed to decode, got: {msg}"
        );
        assert!(
            msg.to_lowercase().contains("panick"),
            "N8: {site} error must name the parser panic cause, got: {msg}"
        );
    }

    /// Single-col fixture with its page content stream(s) replaced by
    /// `content` (first stream crafted bytes, any others emptied).
    fn pdf_with_page_content_replaced(content: &[u8]) -> Vec<u8> {
        let bytes = test_fixtures::single_col_clean_pdf();
        let mut doc = Document::load_mem(&bytes).expect("reload fixture");
        let page_id = *doc.get_pages().get(&1).expect("page 1");
        let contents = {
            let page = match doc.get_object_mut(page_id) {
                Ok(Object::Dictionary(d)) => d,
                other => panic!("page dict: {other:?}"),
            };
            page.get(b"Contents").expect("page Contents").clone()
        };
        let ids: Vec<ObjectId> = match &contents {
            Object::Reference(id) => vec![*id],
            Object::Array(items) => items
                .iter()
                .filter_map(|i| match i {
                    Object::Reference(id) => Some(*id),
                    _ => None,
                })
                .collect(),
            other => panic!("unexpected Contents shape: {other:?}"),
        };
        assert!(
            !ids.is_empty(),
            "N8: fixture page must have a content stream"
        );
        for (i, id) in ids.iter().enumerate() {
            if let Ok(Object::Stream(stream)) = doc.get_object_mut(*id) {
                stream.content = if i == 0 { content.to_vec() } else { Vec::new() };
                let _ = stream.dict.remove(b"Filter");
                // lopdf does not recompute /Length on save; a stale
                // length corrupts the object boundary on reload.
                stream
                    .dict
                    .set("Length", Object::Integer(stream.content.len() as i64));
            }
        }
        let mut buf = Vec::new();
        doc.save_to(&mut buf).expect("fixture pdf serialize");
        buf
    }

    /// XObject-form fixture with the `Fm0` form stream replaced by
    /// `content`.
    fn pdf_with_form_content_replaced(content: &[u8]) -> Vec<u8> {
        let bytes = test_fixtures::xobject_form_pdf();
        let mut doc = Document::load_mem(&bytes).expect("reload fixture");
        let page_id = *doc.get_pages().get(&1).expect("page 1");
        let form_id = {
            let page = resolve_dict(&doc, doc.get_object(page_id).expect("page object"))
                .expect("page dict")
                .clone();
            let resources = resolve_dict(&doc, page.get(b"Resources").expect("Resources"))
                .expect("resources dict")
                .clone();
            let xobjects = resolve_dict(&doc, resources.get(b"XObject").expect("XObject dict"))
                .expect("xobject dict")
                .clone();
            let form_ref = xobjects.get(b"Fm0").expect("Fm0 xobject").clone();
            match form_ref {
                Object::Reference(id) => id,
                other => panic!("Fm0 must be a reference, got {other:?}"),
            }
        };
        if let Ok(Object::Stream(stream)) = doc.get_object_mut(form_id) {
            stream.content = content.to_vec();
            let _ = stream.dict.remove(b"Filter");
            // lopdf does not recompute /Length on save; a stale length
            // corrupts the object boundary on reload.
            stream
                .dict
                .set("Length", Object::Integer(stream.content.len() as i64));
        } else {
            panic!("Fm0 object must be a stream");
        }
        let mut buf = Vec::new();
        doc.save_to(&mut buf).expect("fixture pdf serialize");
        buf
    }

    #[test]
    fn crafted_inline_image_page_content_returns_typed_error_n8() {
        let pdf = pdf_with_page_content_replaced(CRAFTED_INLINE_IMAGE);
        assert_crafted_bytes_present(&pdf, "page content");
        let err = extract_page(&pdf, 0)
            .expect_err("N8: crafted inline image in page content must not panic");
        assert_decode_typed_error(&err, "page content");
    }

    #[test]
    fn crafted_inline_image_form_content_returns_typed_error_n8() {
        let pdf = pdf_with_form_content_replaced(CRAFTED_INLINE_IMAGE);
        assert_crafted_bytes_present(&pdf, "form content");
        let err = extract_page(&pdf, 0)
            .expect_err("N8: crafted inline image in form content must not panic");
        assert_decode_typed_error(&err, "form content");
    }
}
