//! Imaging operations: text/image stamps and whole-page watermarks.
//!
//! Coordinates are PDF user space (origin bottom-left, units are points),
//! matching `x`/`y` parameters and the `/MediaBox`. The input file is
//! never modified: every operation loads the document, edits in memory,
//! and writes only to `out`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use lopdf::{Dictionary, Document, Object, ObjectId};
use serde::Serialize;

use crate::{
    add_page_content, add_page_resource, add_stream_object, escape_pdf_literal, fmt_num, load,
    materialise_inherited_page_attrs, page_box, page_resources, parse_page_range, remap_object,
    resolve_dict, save, validate_opacity, winansi_bytes, EditError, MAX_EXPANDED_CONTENT_REFS,
    MAX_OBJECT_DEPTH,
};

/// Report returned by [`stamp_text`] and [`stamp_image`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StampReport {
    /// Output path written.
    pub output: PathBuf,
    /// Total page count of the document (unchanged by stamping).
    pub page_count: usize,
    /// 1-based page numbers that were stamped.
    pub pages: Vec<usize>,
}

/// Report returned by [`watermark`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WatermarkReport {
    /// Output path written.
    pub output: PathBuf,
    /// Total page count of the document (unchanged by watermarking).
    pub page_count: usize,
    /// Stamp PDF path that was applied.
    pub stamp_pdf: PathBuf,
    /// Whether the stamp was placed under the existing page content.
    pub under: bool,
}

/// Base-14 font names accepted by [`stamp_text`] (WinAnsi, Type1).
const BASE14_FONTS: [&str; 14] = [
    "Helvetica",
    "Helvetica-Bold",
    "Helvetica-Oblique",
    "Helvetica-BoldOblique",
    "Times-Roman",
    "Times-Bold",
    "Times-Italic",
    "Times-BoldItalic",
    "Courier",
    "Courier-Bold",
    "Courier-Oblique",
    "Courier-BoldOblique",
    "Symbol",
    "ZapfDingbats",
];

/// Base resource name for the stamp font. When a page already has an entry
/// under this name (an earlier stamp), a numeric suffix is appended until
/// the name is free — registering under a taken name would silently
/// restamp the earlier stamp with this operation's font. See
/// [`unique_resource_name`].
const STAMP_FONT_NAME: &[u8] = b"RZPDELStampFont";
/// Base resource name for the stamp opacity graphics state (see
/// [`STAMP_FONT_NAME`] for the suffix rule).
const STAMP_GS_NAME: &[u8] = b"RZPDELStampGS";
/// Base resource name for a stamped image XObject.
const STAMP_IMAGE_NAME: &[u8] = b"RZPDELStampImg";
/// Base resource name for the watermark form XObject.
const WATERMARK_NAME: &[u8] = b"RZPDELWatermark";

/// Decoded-pixel budget for a stamped image (8k x 8k guard, mirroring
/// the redraw/core embedded-image budget). Header dimensions are
/// checked before any decode so a tiny file claiming a huge raster is
/// rejected without allocating its pixels; the decoded dimensions are
/// re-checked afterwards as a backstop.
const MAX_IMAGE_PIXELS: u64 = 67_108_864;

/// Total collected (decompressed) stamp `/Contents` byte budget for
/// [`page_content_bytes`]. The visit budget alone does not bound bytes:
/// a doubling DAG sharing one large stream re-appends that stream's
/// decompressed bytes at every leaf, multiplying memory and output
/// while staying under the visit cap. 64 MiB is far above any real
/// stamp page (whose content is typically a few KiB) yet keeps the
/// expanded form-XObject stream — and its in-memory copy — bounded.
const MAX_STAMP_CONTENT_BYTES: usize = 64 * 1024 * 1024;

/// Reject zero or over-budget claimed dimensions with a typed error
/// naming the dimensions and the budget.
fn check_pixel_budget(image_path: &Path, pixel_w: u32, pixel_h: u32) -> Result<(), EditError> {
    if pixel_w == 0 || pixel_h == 0 {
        return Err(EditError::Image {
            path: image_path.to_path_buf(),
            reason: "image has zero pixel dimensions".to_string(),
        });
    }
    if u64::from(pixel_w) * u64::from(pixel_h) > MAX_IMAGE_PIXELS {
        return Err(EditError::Image {
            path: image_path.to_path_buf(),
            reason: format!(
                "image dimensions {pixel_w}x{pixel_h} exceed the pixel budget of \
                 {MAX_IMAGE_PIXELS} pixels"
            ),
        });
    }
    Ok(())
}

/// Allocate a resource name unused on `page_id` in `category`.
///
/// Returns `base` itself when free; otherwise `base` with a numeric suffix
/// (`RZPDELStampImg1`, `RZPDELStampImg2`, …) until free. Inherited page
/// attributes are materialised first so names inherited from the page tree
/// count as taken. The taken set is finite (one page's existing entries)
/// and the candidates are distinct, so the search terminates within
/// `taken.len() + 1` probes.
fn unique_resource_name(
    doc: &mut Document,
    page_id: ObjectId,
    category: &str,
    base: &[u8],
) -> Vec<u8> {
    materialise_inherited_page_attrs(doc, page_id);
    let resources = page_resources(doc, page_id);
    let taken: Vec<Vec<u8>> = resources
        .get(category.as_bytes())
        .ok()
        .and_then(|obj| resolve_dict(doc, obj))
        .map(|dict| dict.iter().map(|(name, _)| name.clone()).collect())
        .unwrap_or_default();
    if !taken.iter().any(|name| name.as_slice() == base) {
        return base.to_vec();
    }
    let base = String::from_utf8_lossy(base);
    let mut suffix = 1u64;
    loop {
        let candidate = format!("{base}{suffix}").into_bytes();
        if !taken.contains(&candidate) {
            return candidate;
        }
        suffix += 1;
    }
}

/// Validate a base-14 font name, returning the canonical BaseFont name.
fn validate_font(font: &str) -> Result<String, EditError> {
    if BASE14_FONTS.contains(&font) {
        Ok(font.to_string())
    } else {
        Err(EditError::InvalidStamp {
            reason: format!(
                "unknown base-14 font '{font}': expected one of {}",
                BASE14_FONTS.join(", ")
            ),
        })
    }
}

/// Validate an RGB colour (each component finite and in 0..=1).
fn validate_color(color: [f32; 3]) -> Result<[f32; 3], EditError> {
    for component in color {
        if !component.is_finite() || !(0.0..=1.0).contains(&component) {
            return Err(EditError::InvalidColor {
                color: format!("{color:?}"),
                reason: "each RGB component must be a finite number in 0..=1".to_string(),
            });
        }
    }
    Ok(color)
}

/// Register the opacity ExtGState on a page under an unused name and
/// return that name, so a later stamp cannot restamp an earlier one.
fn register_opacity(doc: &mut Document, page_id: ObjectId, opacity: f64) -> Vec<u8> {
    let name = unique_resource_name(doc, page_id, "ExtGState", STAMP_GS_NAME);
    let mut gs = Dictionary::new();
    gs.set("Type", Object::Name(b"ExtGState".to_vec()));
    gs.set("ca", Object::Real(opacity as f32));
    gs.set("CA", Object::Real(opacity as f32));
    let gs_id = doc.add_object(Object::Dictionary(gs));
    add_page_resource(doc, page_id, "ExtGState", &name, Object::Reference(gs_id));
    name
}

/// Resolve the selected 1-based pages for `page_spec` (`None` = all pages).
fn selected_pages(
    doc: &Document,
    input: &Path,
    page_spec: Option<&str>,
) -> Result<(usize, Vec<usize>), EditError> {
    let total = doc.get_pages().len();
    if total == 0 {
        return Err(EditError::NoPages {
            path: input.to_path_buf(),
        });
    }
    let pages = match page_spec {
        Some(spec) => parse_page_range(spec, total)?,
        None => (1..=total).collect(),
    };
    Ok((total, pages))
}

fn page_id_for(doc: &Document, _input: &Path, page_no: usize) -> Result<ObjectId, EditError> {
    let total = doc.get_pages().len();
    doc.get_pages()
        .get(&(page_no as u32))
        .copied()
        .ok_or(EditError::PageRangeOutOfRange {
            token: page_no.to_string(),
            page_count: total,
        })
}

/// Stamp `text` onto the selected pages of `input`, writing `out`.
///
/// `x`/`y` are PDF user-space coordinates (origin bottom-left) of the
/// text baseline start; `rotation` is in degrees counter-clockwise;
/// `opacity` must be in 0..=1; `color` is `[r, g, b]` with each component
/// in 0..=1; `font` is a base-14 font name (e.g. `"Helvetica-Bold"`).
/// `page_spec` is a 1-based range such as `"1-3,7"` (`None` = all pages).
///
/// # Limits
///
/// Text is drawn with a base-14 Type1 font in WinAnsi encoding, so
/// characters outside WinAnsi are drawn as `?`. The input file is never
/// modified.
#[allow(clippy::too_many_arguments)]
pub fn stamp_text(
    input: &Path,
    out: &Path,
    page_spec: Option<&str>,
    text: &str,
    x: f64,
    y: f64,
    font_size: f64,
    rotation: f64,
    opacity: f64,
    color: [f32; 3],
    font: &str,
) -> Result<StampReport, EditError> {
    if text.is_empty() {
        return Err(EditError::InvalidStamp {
            reason: "stamp text must not be empty".to_string(),
        });
    }
    if !font_size.is_finite() || font_size <= 0.0 {
        return Err(EditError::InvalidStamp {
            reason: format!("font_size must be a positive finite number, got {font_size}"),
        });
    }
    if !x.is_finite() || !y.is_finite() || !rotation.is_finite() {
        return Err(EditError::InvalidStamp {
            reason: "x, y and rotation must be finite numbers".to_string(),
        });
    }
    let opacity = validate_opacity(opacity)?;
    let color = validate_color(color)?;
    let font = validate_font(font)?;

    let mut doc = load(input)?;
    let (total, pages) = selected_pages(&doc, input, page_spec)?;

    // One shared base-14 font object for every stamped page.
    let mut font_dict = Dictionary::new();
    font_dict.set("Type", Object::Name(b"Font".to_vec()));
    font_dict.set("Subtype", Object::Name(b"Type1".to_vec()));
    font_dict.set("BaseFont", Object::Name(font.as_bytes().to_vec()));
    font_dict.set("Encoding", Object::Name(b"WinAnsiEncoding".to_vec()));
    let font_id = doc.add_object(Object::Dictionary(font_dict));

    let radians = rotation.to_radians();
    let (cos, sin) = (radians.cos(), radians.sin());
    let mut literal = Vec::with_capacity(text.len() + 2);
    literal.push(b'(');
    literal.extend_from_slice(&escape_pdf_literal(&winansi_bytes(text)));
    literal.push(b')');

    // Resource names are allocated per page: pages may already carry
    // earlier stamps under the base names, and content streams must
    // reference the name actually registered on that page.
    for page_no in &pages {
        let page_id = page_id_for(&doc, input, *page_no)?;
        let gs_name = register_opacity(&mut doc, page_id, validate_opacity(opacity)?);
        let font_name = unique_resource_name(&mut doc, page_id, "Font", STAMP_FONT_NAME);
        add_page_resource(
            &mut doc,
            page_id,
            "Font",
            &font_name,
            Object::Reference(font_id),
        );
        let mut content = format!(
            "q /{} gs {} {} {} rg BT /{} {} Tf {} {} {} {} {} {} Tm (",
            String::from_utf8_lossy(&gs_name),
            fmt_num(f64::from(color[0])),
            fmt_num(f64::from(color[1])),
            fmt_num(f64::from(color[2])),
            String::from_utf8_lossy(&font_name),
            fmt_num(font_size),
            fmt_num(cos),
            fmt_num(sin),
            fmt_num(-sin),
            fmt_num(cos),
            fmt_num(x),
            fmt_num(y),
        )
        .into_bytes();
        content.extend_from_slice(&literal[1..literal.len() - 1]);
        content.extend_from_slice(b") Tj ET Q\n");
        add_page_content(&mut doc, page_id, content, false)?;
    }
    save(&mut doc, out)?;
    Ok(StampReport {
        output: out.to_path_buf(),
        page_count: total,
        pages,
    })
}

/// Stamp an image file onto the selected pages of `input`, writing `out`.
///
/// The image (PNG or JPEG) is placed with its lower-left corner logic via
/// `cm` at (`x`, `y`) scaled to `width` x `height` points (PDF user
/// space, origin bottom-left). `page_spec` is a 1-based range such as
/// `"1-3,7"` (`None` = all pages). `opacity` must be in 0..=1.
///
/// # Limits
///
/// PNG/JPEG files are decoded with the `image` crate and re-encoded as a
/// FlateDecode DeviceRGB XObject. Transparency is preserved: RGBA images
/// get a separate grayscale SMask XObject carrying the alpha channel.
/// Images claiming more than [`MAX_IMAGE_PIXELS`] pixels are rejected
/// from their header before decoding. 16-bit and CMYK JPEGs are
/// converted to 8-bit RGB by the decoder. The
/// input PDF file is never modified.
#[allow(clippy::too_many_arguments)]
pub fn stamp_image(
    input: &Path,
    out: &Path,
    page_spec: Option<&str>,
    image_path: &Path,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    opacity: f64,
) -> Result<StampReport, EditError> {
    if !width.is_finite() || width <= 0.0 || !height.is_finite() || height <= 0.0 {
        return Err(EditError::InvalidStamp {
            reason: format!(
                "image width/height must be positive finite numbers, got {width}x{height}"
            ),
        });
    }
    if !x.is_finite() || !y.is_finite() {
        return Err(EditError::InvalidStamp {
            reason: "x and y must be finite numbers".to_string(),
        });
    }
    let opacity = validate_opacity(opacity)?;
    // Header-only dimensions first: a hostile header must be rejected
    // by the pixel budget without decoding (or allocating) its pixels.
    // When the header cannot be read, the decode below reports the
    // decodability error as before.
    let header_dimensions = image::ImageReader::open(image_path)
        .ok()
        .and_then(|reader| reader.with_guessed_format().ok())
        .and_then(|reader| reader.into_dimensions().ok());
    if let Some((header_w, header_h)) = header_dimensions {
        check_pixel_budget(image_path, header_w, header_h)?;
    }
    let image = image::open(image_path).map_err(|e| EditError::Image {
        path: image_path.to_path_buf(),
        reason: format!("cannot read/decode image: {e}"),
    })?;
    let (pixel_w, pixel_h) = (image.width(), image.height());
    check_pixel_budget(image_path, pixel_w, pixel_h)?;
    let has_alpha = image.color().has_alpha();
    let rgb = image.to_rgb8();
    let alpha = if has_alpha {
        Some(image.to_rgba8())
    } else {
        None
    };

    let mut doc = load(input)?;
    let (total, pages) = selected_pages(&doc, input, page_spec)?;

    let mut smask_ref = None;
    if let Some(rgba) = &alpha {
        let mut mask: Vec<u8> = Vec::with_capacity((pixel_w * pixel_h) as usize);
        for pixel in rgba.pixels() {
            mask.push(pixel[3]);
        }
        let mut mask_dict = Dictionary::new();
        mask_dict.set("Type", Object::Name(b"XObject".to_vec()));
        mask_dict.set("Subtype", Object::Name(b"Image".to_vec()));
        mask_dict.set("Width", Object::Integer(i64::from(pixel_w)));
        mask_dict.set("Height", Object::Integer(i64::from(pixel_h)));
        mask_dict.set("ColorSpace", Object::Name(b"DeviceGray".to_vec()));
        mask_dict.set("BitsPerComponent", Object::Integer(8));
        let mask_id = add_stream_object(&mut doc, mask_dict, mask);
        smask_ref = Some(mask_id);
    }

    let mut img_dict = Dictionary::new();
    img_dict.set("Type", Object::Name(b"XObject".to_vec()));
    img_dict.set("Subtype", Object::Name(b"Image".to_vec()));
    img_dict.set("Width", Object::Integer(i64::from(pixel_w)));
    img_dict.set("Height", Object::Integer(i64::from(pixel_h)));
    img_dict.set("ColorSpace", Object::Name(b"DeviceRGB".to_vec()));
    img_dict.set("BitsPerComponent", Object::Integer(8));
    if let Some(mask_id) = smask_ref {
        img_dict.set("SMask", Object::Reference(mask_id));
    }
    let img_id = add_stream_object(&mut doc, img_dict, rgb.into_raw());

    for page_no in &pages {
        let page_id = page_id_for(&doc, input, *page_no)?;
        let gs_name = register_opacity(&mut doc, page_id, opacity);
        let image_name = unique_resource_name(&mut doc, page_id, "XObject", STAMP_IMAGE_NAME);
        add_page_resource(
            &mut doc,
            page_id,
            "XObject",
            &image_name,
            Object::Reference(img_id),
        );
        let content = format!(
            "q /{} gs {} 0 0 {} {} {} cm /{} Do Q\n",
            String::from_utf8_lossy(&gs_name),
            fmt_num(width),
            fmt_num(height),
            fmt_num(x),
            fmt_num(y),
            String::from_utf8_lossy(&image_name),
        );
        add_page_content(&mut doc, page_id, content.into_bytes(), false)?;
    }
    save(&mut doc, out)?;
    Ok(StampReport {
        output: out.to_path_buf(),
        page_count: total,
        pages,
    })
}

/// Concatenated (decompressed) content bytes of a page in `doc`.
///
/// Bounded like `expand_content_refs` in `lib.rs`: a countable
/// per-page visit budget (`MAX_EXPANDED_CONTENT_REFS`, decremented on
/// every visit), a total collected-bytes budget
/// (`MAX_STAMP_CONTENT_BYTES`), plus an active-path set of indirect
/// ids. A stamp `/Contents` array that references itself (directly or
/// through a cycle) is therefore a typed
/// [`EditError::ContentExpansionTooLarge`], never unbounded recursion,
/// and a doubling DAG of shared arrays/streams stops as soon as
/// either budget is exhausted instead of multiplying visits or bytes
/// without bound. A stream referenced twice by siblings still expands
/// twice (counting against both budgets) — only ids on the current
/// path count as a cycle.
fn page_content_bytes(doc: &Document, page_id: ObjectId) -> Result<Vec<u8>, EditError> {
    let dict = doc.get_dictionary(page_id).map_err(|e| EditError::Parse {
        path: Path::new("<stamp pdf>").to_path_buf(),
        source: e,
    })?;
    let contents = match dict.get(b"Contents") {
        Ok(obj) => obj.clone(),
        Err(_) => return Ok(Vec::new()),
    };
    let mut out = Vec::new();
    fn collect(
        doc: &Document,
        obj: &Object,
        out: &mut Vec<u8>,
        depth: usize,
        remaining: &mut usize,
        active: &mut HashSet<ObjectId>,
    ) -> Result<(), EditError> {
        if depth > MAX_OBJECT_DEPTH || *remaining == 0 {
            return Err(EditError::ContentExpansionTooLarge {
                limit: MAX_EXPANDED_CONTENT_REFS,
            });
        }
        *remaining -= 1;
        match obj {
            Object::Reference(id) => {
                if !active.insert(*id) {
                    return Err(EditError::ContentExpansionTooLarge {
                        limit: MAX_EXPANDED_CONTENT_REFS,
                    });
                }
                let result = doc
                    .get_object(*id)
                    .map_err(|e| EditError::Parse {
                        path: Path::new("<stamp pdf>").to_path_buf(),
                        source: e,
                    })
                    .and_then(|target| collect(doc, target, out, depth + 1, remaining, active));
                active.remove(id);
                result
            }
            Object::Stream(stream) => {
                let bytes = stream
                    .decompressed_content()
                    .map_err(|e| EditError::Parse {
                        path: Path::new("<stamp pdf>").to_path_buf(),
                        source: e,
                    })?;
                // Charge bytes (plus the '\n' appended below) before
                // extending: DAG-shared streams re-append per leaf, so
                // visits alone do not bound collected size.
                let total = out
                    .len()
                    .checked_add(bytes.len())
                    .and_then(|n| n.checked_add(1));
                if total.is_none_or(|total| total > MAX_STAMP_CONTENT_BYTES) {
                    return Err(EditError::ContentExpansionTooLarge {
                        limit: MAX_STAMP_CONTENT_BYTES,
                    });
                }
                out.extend_from_slice(&bytes);
                out.push(b'\n');
                Ok(())
            }
            Object::Array(items) => {
                for item in items {
                    collect(doc, item, out, depth + 1, remaining, active)?;
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }
    let mut remaining = MAX_EXPANDED_CONTENT_REFS;
    let mut active = HashSet::new();
    collect(doc, &contents, &mut out, 0, &mut remaining, &mut active)?;
    Ok(out)
}

/// Object ids reachable from the stamp page's entries, excluding
/// `/Parent` (the page tree, which would pull in every stamp page) and
/// `/Annots` (annotations are not carried). Bounded by the visited set:
/// each id is enqueued/processed once, so hostile cycles terminate.
fn reachable_stamp_ids(doc: &Document, page_id: ObjectId) -> std::collections::HashSet<ObjectId> {
    fn collect_refs(obj: &Object, depth: usize, out: &mut Vec<ObjectId>) {
        if depth > MAX_OBJECT_DEPTH {
            return;
        }
        match obj {
            Object::Reference(id) => out.push(*id),
            Object::Array(items) => {
                for item in items {
                    collect_refs(item, depth + 1, out);
                }
            }
            Object::Dictionary(dict) => {
                for (_, value) in dict.iter() {
                    collect_refs(value, depth + 1, out);
                }
            }
            Object::Stream(stream) => {
                for (_, value) in stream.dict.iter() {
                    collect_refs(value, depth + 1, out);
                }
            }
            _ => {}
        }
    }
    let mut reachable = std::collections::HashSet::new();
    let mut worklist: Vec<ObjectId> = Vec::new();
    if let Ok(page) = doc.get_dictionary(page_id) {
        for (key, value) in page.iter() {
            if key == b"Parent" || key == b"Annots" {
                continue;
            }
            collect_refs(value, 0, &mut worklist);
        }
    }
    while let Some(id) = worklist.pop() {
        if !reachable.insert(id) {
            continue;
        }
        if let Ok(obj) = doc.get_object(id) {
            collect_refs(obj, 0, &mut worklist);
        }
    }
    reachable
}

/// Overlay (or, with `under = true`, underlay) the first page of
/// `stamp_pdf` onto every page of `input`, writing `out`.
///
/// The stamp page is scaled from its own `/MediaBox` onto each target
/// page's `/MediaBox`, so differently-sized pages each get a full-page
/// stamp. The input and stamp files are never modified.
///
/// # Limits
///
/// Only the first page of `stamp_pdf` is used. Objects reachable from the
/// stamp page (fonts, images, ...) are copied into the output with
/// remapped references; annotations on the stamp page are not carried.
pub fn watermark(
    input: &Path,
    out: &Path,
    stamp_pdf: &Path,
    under: bool,
) -> Result<WatermarkReport, EditError> {
    let mut doc = load(input)?;
    let total = doc.get_pages().len();
    if total == 0 {
        return Err(EditError::NoPages {
            path: input.to_path_buf(),
        });
    }
    let mut stamp_doc = load(stamp_pdf)?;
    let stamp_pages = stamp_doc.get_pages();
    let stamp_page_id = stamp_pages
        .get(&1)
        .copied()
        .ok_or_else(|| EditError::NoPages {
            path: stamp_pdf.to_path_buf(),
        })?;
    materialise_inherited_page_attrs(&mut stamp_doc, stamp_page_id);
    let stamp_box = page_box(&stamp_doc, stamp_page_id);
    let stamp_content = page_content_bytes(&stamp_doc, stamp_page_id).map_err(|e| match e {
        EditError::Parse { source, .. } => EditError::Parse {
            path: stamp_pdf.to_path_buf(),
            source,
        },
        other => other,
    })?;
    let stamp_resources = {
        let dict = stamp_doc
            .get_dictionary(stamp_page_id)
            .map_err(|e| EditError::Parse {
                path: stamp_pdf.to_path_buf(),
                source: e,
            })?;
        dict.get(b"Resources")
            .ok()
            .and_then(|obj| resolve_dict(&stamp_doc, obj))
            .unwrap_or_default()
    };

    // Copy only the objects reachable from the stamp page (fonts, images,
    // content, ...) with fresh ids, remapping references, then build the
    // stamp page as a Form XObject. Unreachable stamp objects (other
    // pages, orphans, the stamp page itself) are not copied.
    let reachable = reachable_stamp_ids(&stamp_doc, stamp_page_id);
    let mut map: HashMap<ObjectId, ObjectId> = HashMap::with_capacity(reachable.len());
    for old_id in stamp_doc.objects.keys() {
        if !reachable.contains(old_id) {
            continue;
        }
        doc.max_id += 1;
        map.insert(*old_id, (doc.max_id, 0));
    }
    for (old_id, object) in &stamp_doc.objects {
        if !reachable.contains(old_id) {
            continue;
        }
        let mut cloned = object.clone();
        remap_object(&mut cloned, &map, 0).map_err(|()| EditError::NestingTooDeep {
            path: stamp_pdf.to_path_buf(),
        })?;
        if let Some(new_id) = map.get(old_id) {
            doc.objects.insert(*new_id, cloned);
        }
    }
    let mut form_dict = Dictionary::new();
    form_dict.set("Type", Object::Name(b"XObject".to_vec()));
    form_dict.set("Subtype", Object::Name(b"Form".to_vec()));
    form_dict.set(
        "BBox",
        Object::Array(
            stamp_box
                .iter()
                .map(|v| Object::Real(*v as f32))
                .collect::<Vec<_>>(),
        ),
    );
    form_dict.set(
        "Matrix",
        Object::Array(vec![
            Object::Integer(1),
            Object::Integer(0),
            Object::Integer(0),
            Object::Integer(1),
            Object::Integer(0),
            Object::Integer(0),
        ]),
    );
    // Remap the stamp page's resources through the copy map.
    let mut resources_obj = Object::Dictionary(stamp_resources);
    remap_object(&mut resources_obj, &map, 0).map_err(|()| EditError::NestingTooDeep {
        path: stamp_pdf.to_path_buf(),
    })?;
    if let Object::Dictionary(resources) = resources_obj {
        form_dict.set("Resources", Object::Dictionary(resources));
    }
    let form_id = add_stream_object(&mut doc, form_dict, stamp_content);

    let page_ids: Vec<ObjectId> = doc.get_pages().values().copied().collect();
    let stamp_w = stamp_box[2] - stamp_box[0];
    let stamp_h = stamp_box[3] - stamp_box[1];
    if stamp_w <= 0.0 || stamp_h <= 0.0 || !stamp_w.is_finite() || !stamp_h.is_finite() {
        return Err(EditError::InvalidStamp {
            reason: format!("stamp page has an empty /MediaBox {stamp_box:?}"),
        });
    }
    for page_id in page_ids {
        let target_box = page_box(&doc, page_id);
        let sx = (target_box[2] - target_box[0]) / stamp_w;
        let sy = (target_box[3] - target_box[1]) / stamp_h;
        let tx = target_box[0] - stamp_box[0] * sx;
        let ty = target_box[1] - stamp_box[1] * sy;
        let watermark_name = unique_resource_name(&mut doc, page_id, "XObject", WATERMARK_NAME);
        add_page_resource(
            &mut doc,
            page_id,
            "XObject",
            &watermark_name,
            Object::Reference(form_id),
        );
        let content = format!(
            "q {} 0 0 {} {} {} cm /{} Do Q\n",
            fmt_num(sx),
            fmt_num(sy),
            fmt_num(tx),
            fmt_num(ty),
            String::from_utf8_lossy(&watermark_name),
        );
        add_page_content(&mut doc, page_id, content.into_bytes(), under)?;
    }
    save(&mut doc, out)?;
    Ok(WatermarkReport {
        output: out.to_path_buf(),
        page_count: total,
        stamp_pdf: stamp_pdf.to_path_buf(),
        under,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_path(tag: &str, ext: &str) -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "razorpdf-img-{tag}-{}-{n}.{ext}",
            std::process::id()
        ))
    }

    fn write_pdf(tag: &str, bytes: &[u8]) -> PathBuf {
        let path = temp_path(tag, "pdf");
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

    fn page_content(path: &Path, page_no: u32) -> Vec<u8> {
        let doc = Document::load(path).expect("reload");
        let page_id = *doc.get_pages().get(&page_no).expect("page exists");
        let dict = doc.get_dictionary(page_id).expect("page dict").clone();
        let contents = dict.get(b"Contents").expect("contents").clone();
        let mut out = Vec::new();
        let collect = |obj: &Object, out: &mut Vec<u8>| match obj {
            Object::Reference(id) => {
                if let Ok(target) = doc.get_object(*id) {
                    match target {
                        Object::Stream(stream) => {
                            out.extend_from_slice(
                                &stream.decompressed_content().expect("decompress"),
                            );
                        }
                        Object::Array(_) => {}
                        _ => {}
                    }
                    if let Object::Array(items) = target.clone() {
                        for item in &items {
                            if let Ok(id2) = item.as_reference() {
                                if let Ok(Object::Stream(s)) = doc.get_object(id2) {
                                    out.extend_from_slice(
                                        &s.decompressed_content().expect("decompress"),
                                    );
                                }
                            }
                        }
                    }
                }
            }
            Object::Array(items) => {
                for item in items {
                    if let Ok(id) = item.as_reference() {
                        if let Ok(Object::Stream(s)) = doc.get_object(id) {
                            out.extend_from_slice(&s.decompressed_content().expect("decompress"));
                        }
                    }
                }
            }
            Object::Stream(stream) => {
                out.extend_from_slice(&stream.decompressed_content().expect("decompress"));
            }
            _ => {}
        };
        collect(&contents, &mut out);
        out
    }

    #[test]
    fn stamp_text_only_selected_page_and_input_unchanged() {
        let src = write_pdf(
            "stamp-src",
            &razorpdf_core::test_fixtures::split_paragraph_pdf(),
        );
        let before_bytes = std::fs::read(&src).expect("read input");
        let page1_before = page_content(&src, 1);
        let out = temp_path("stamp-out", "pdf");
        let report = stamp_text(
            &src,
            &out,
            Some("2"),
            "STAMPED77",
            72.0,
            700.0,
            18.0,
            0.0,
            0.5,
            [1.0, 0.0, 0.0],
            "Helvetica-Bold",
        )
        .expect("stamp_text");
        assert_eq!(report.page_count, 2);
        assert_eq!(report.pages, vec![2]);
        // Input file byte-identical.
        assert_eq!(std::fs::read(&src).expect("reread input"), before_bytes);
        // Page 1 untouched, page 2 grew and carries the stamp.
        assert_eq!(page_content(&out, 1), page1_before);
        let content2 = page_content(&out, 2);
        assert!(
            content2.windows(9).any(|w| w == b"STAMPED77"),
            "stamp missing page-2 content: {}",
            String::from_utf8_lossy(&content2)
        );
        assert!(content2.len() > page_content(&src, 2).len());
        let texts = extracted_text(&out);
        assert_eq!(texts.len(), 2);
        assert!(!texts[0].contains("STAMPED77"), "page1: {}", texts[0]);
        assert!(texts[1].contains("STAMPED77"), "page2: {}", texts[1]);
        for p in [&src, &out] {
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn stamp_text_rejects_bad_args() {
        let src = write_pdf(
            "stamp-bad-src",
            &razorpdf_core::test_fixtures::single_col_clean_pdf(),
        );
        let out = temp_path("stamp-bad-out", "pdf");
        let err = stamp_text(
            &src,
            &out,
            None,
            "X",
            0.0,
            0.0,
            12.0,
            0.0,
            1.5,
            [0.0; 3],
            "Helvetica",
        )
        .expect_err("opacity > 1");
        assert!(matches!(err, EditError::InvalidOpacity { .. }), "{err:?}");
        assert!(err.to_string().contains("1.5"), "{err}");
        let err = stamp_text(
            &src,
            &out,
            None,
            "X",
            0.0,
            0.0,
            12.0,
            0.0,
            0.5,
            [0.0; 3],
            "NoSuchFont",
        )
        .expect_err("unknown font");
        assert!(err.to_string().contains("NoSuchFont"), "{err}");
        let err = stamp_text(
            &src,
            &out,
            None,
            "X",
            0.0,
            0.0,
            12.0,
            0.0,
            0.5,
            [2.0, 0.0, 0.0],
            "Helvetica",
        )
        .expect_err("color > 1");
        assert!(matches!(err, EditError::InvalidColor { .. }), "{err:?}");
        assert!(!out.exists(), "no output on rejected stamp");
        let _ = std::fs::remove_file(&src);
    }

    #[test]
    fn stamp_image_embeds_sized_xobject_and_preserves_alpha() {
        let src = write_pdf(
            "img-stamp-src",
            &razorpdf_core::test_fixtures::single_col_clean_pdf(),
        );
        let img_path = temp_path("img-stamp", "png");
        let mut rgba = image::RgbaImage::new(3, 2);
        for (x, y, p) in [
            (0u32, 0u32, image::Rgba([255, 0, 0, 255])),
            (1, 1, image::Rgba([0, 255, 0, 0])),
            (2, 0, image::Rgba([0, 0, 255, 128])),
        ] {
            rgba.put_pixel(x, y, p);
        }
        image::DynamicImage::ImageRgba8(rgba)
            .save(&img_path)
            .expect("write png");
        assert!(std::fs::read(&img_path).expect("png bytes").len() > 20);
        let src_before = std::fs::read(&src).expect("read input");

        let missing = temp_path("img-missing", "png");
        let missing_out = temp_path("img-missing-out", "pdf");
        let err = stamp_image(
            &src,
            &missing_out,
            None,
            &missing,
            10.0,
            10.0,
            50.0,
            40.0,
            1.0,
        )
        .expect_err("missing image must fail");
        assert!(matches!(err, EditError::Image { .. }), "{err:?}");
        assert!(!missing_out.exists());

        let out = temp_path("img-stamp-out", "pdf");
        let report = stamp_image(&src, &out, None, &img_path, 100.0, 600.0, 60.0, 40.0, 0.8)
            .expect("stamp_image");
        assert_eq!(report.page_count, 1);
        let doc = Document::load(&out).expect("reload stamped");
        let mut found = None;
        for object in doc.objects.values() {
            if let Object::Stream(stream) = object {
                if stream.dict.get(b"Subtype").and_then(Object::as_name).ok()
                    == Some(b"Image".as_slice())
                    && stream.dict.get(b"Width").and_then(Object::as_i64).ok() == Some(3)
                {
                    found = Some(stream.clone());
                }
            }
        }
        let stream = found.expect("image XObject with width 3");
        assert_eq!(
            stream.dict.get(b"Height").and_then(Object::as_i64).ok(),
            Some(2)
        );
        assert!(stream.dict.get(b"SMask").is_ok(), "alpha SMask expected");
        // Input file byte-identical.
        assert_eq!(std::fs::read(&src).expect("reread input"), src_before);
        for p in [&src, &img_path, &out] {
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn watermark_keeps_page_count_over_and_under() {
        let src = write_pdf(
            "wm-src",
            &razorpdf_core::test_fixtures::split_paragraph_pdf(),
        );
        let src_before = std::fs::read(&src).expect("read input");
        let stamp = write_pdf(
            "wm-stamp",
            &razorpdf_core::test_fixtures::single_col_clean_pdf(),
        );
        let stamp_before = std::fs::read(&stamp).expect("read stamp");
        for under in [false, true] {
            let out = temp_path(if under { "wm-under" } else { "wm-over" }, "pdf");
            let report = watermark(&src, &out, &stamp, under).expect("watermark");
            assert_eq!(report.page_count, 2);
            assert_eq!(report.under, under);
            let doc = Document::load(&out).expect("reload watermarked");
            assert_eq!(doc.get_pages().len(), 2);
            for page_id in doc.get_pages().values() {
                let resources = crate::page_resources(&doc, *page_id);
                let xobjects = resources.get(b"XObject").expect("xobjects").clone();
                let xdict = resolve_dict(&doc, &xobjects).expect("xobject dict");
                let form_ref = xdict
                    .get(b"RZPDELWatermark")
                    .expect("watermark form")
                    .as_reference()
                    .expect("form ref");
                match doc.get_object(form_ref).expect("form object") {
                    Object::Stream(stream) => {
                        assert_eq!(
                            stream.dict.get(b"Subtype").and_then(Object::as_name).ok(),
                            Some(b"Form".as_slice())
                        );
                        assert!(stream.dict.get(b"BBox").is_ok());
                    }
                    other => panic!("watermark form is not a stream: {other:?}"),
                }
            }
            let _ = std::fs::remove_file(&out);
        }
        // Input and stamp files byte-identical.
        assert_eq!(std::fs::read(&src).expect("reread input"), src_before);
        assert_eq!(std::fs::read(&stamp).expect("reread stamp"), stamp_before);
        for p in [&src, &stamp] {
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn stamp_text_em_dash_draws_winansi_glyph_not_question_mark() {
        let src = write_pdf(
            "stamp-dash-src",
            &razorpdf_core::test_fixtures::single_col_clean_pdf(),
        );
        let out = temp_path("stamp-dash-out", "pdf");
        stamp_text(
            &src,
            &out,
            None,
            "A—B",
            72.0,
            700.0,
            18.0,
            0.0,
            1.0,
            [0.0; 3],
            "Helvetica",
        )
        .expect("stamp_text em dash");
        let content = page_content(&out, 1);
        // Em dash is WinAnsi 0x97, written as an octal escape in the literal.
        assert!(
            content.windows(4).any(|w| w == b"\\227"),
            "em-dash WinAnsi byte (\\227) missing: {}",
            String::from_utf8_lossy(&content)
        );
        assert!(
            !content.windows(3).any(|w| w == b"A?B"),
            "em dash degraded to '?': {}",
            String::from_utf8_lossy(&content)
        );
        for p in [&src, &out] {
            let _ = std::fs::remove_file(p);
        }
    }

    /// One-page stamp PDF whose reachable objects are exactly its font and
    /// content stream, plus one orphan object no page references.
    fn stamp_fixture_with_orphan(tag: &str) -> PathBuf {
        let mut doc = Document::with_version("1.7");
        let mut font = Dictionary::new();
        font.set("Type", Object::Name(b"Font".to_vec()));
        font.set("Subtype", Object::Name(b"Type1".to_vec()));
        font.set("BaseFont", Object::Name(b"Helvetica".to_vec()));
        let font_id = doc.add_object(Object::Dictionary(font));
        let content_id =
            crate::add_stream_object(&mut doc, Dictionary::new(), b"BT (WM) Tj ET\n".to_vec());
        let orphan_id = doc.add_object(Object::string_literal("ZZZUNREACHABLE77"));
        let _ = orphan_id;
        let mut pages = Dictionary::new();
        pages.set("Type", Object::Name(b"Pages".to_vec()));
        pages.set("Count", Object::Integer(1));
        let pages_id = doc.add_object(Object::Dictionary(pages));
        let mut fonts = Dictionary::new();
        fonts.set("F1", Object::Reference(font_id));
        let mut resources = Dictionary::new();
        resources.set("Font", Object::Dictionary(fonts));
        let mut page = Dictionary::new();
        page.set("Type", Object::Name(b"Page".to_vec()));
        page.set("Parent", Object::Reference(pages_id));
        page.set(
            "MediaBox",
            Object::Array(vec![
                Object::Integer(0),
                Object::Integer(0),
                Object::Integer(612),
                Object::Integer(792),
            ]),
        );
        page.set("Contents", Object::Reference(content_id));
        page.set("Resources", Object::Dictionary(resources));
        let page_id = doc.add_object(Object::Dictionary(page));
        if let Ok(Object::Dictionary(pages_dict)) = doc.get_object_mut(pages_id) {
            pages_dict.set("Kids", Object::Array(vec![Object::Reference(page_id)]));
        }
        let mut catalog = Dictionary::new();
        catalog.set("Type", Object::Name(b"Catalog".to_vec()));
        catalog.set("Pages", Object::Reference(pages_id));
        let catalog_id = doc.add_object(Object::Dictionary(catalog));
        doc.trailer.set("Root", Object::Reference(catalog_id));
        let path = temp_path(tag, "pdf");
        doc.save(&path).expect("write stamp fixture");
        path
    }

    #[test]
    fn watermark_copies_only_reachable_stamp_objects() {
        let src = write_pdf(
            "wm-prune-src",
            &razorpdf_core::test_fixtures::single_col_clean_pdf(),
        );
        let src_count = Document::load(&src).expect("load src").objects.len();
        let stamp = stamp_fixture_with_orphan("wm-prune-stamp");
        let out = temp_path("wm-prune-out", "pdf");
        watermark(&src, &out, &stamp, false).expect("watermark");
        let doc = Document::load(&out).expect("reload watermarked");
        // +2 reachable copies (font, content) +1 form XObject +1 page content.
        assert_eq!(doc.objects.len(), src_count + 4, "object count");
        let rendered: Vec<String> = doc.objects.values().map(|o| format!("{o:?}")).collect();
        assert!(
            !rendered.iter().any(|o| o.contains("ZZZUNREACHABLE77")),
            "unreachable stamp object copied: {rendered:?}"
        );
        for p in [&src, &stamp, &out] {
            let _ = std::fs::remove_file(p);
        }
    }

    // --- D9: repeated stamps must not overwrite earlier resource entries ---

    fn resource_category(doc: &Document, page_id: ObjectId, category: &str) -> Dictionary {
        let resources = crate::page_resources(doc, page_id);
        resources
            .get(category.as_bytes())
            .ok()
            .and_then(|obj| resolve_dict(doc, obj))
            .unwrap_or_default()
    }

    fn font_basefonts(doc: &Document, page_id: ObjectId) -> std::collections::BTreeSet<String> {
        let fonts = resource_category(doc, page_id, "Font");
        let mut out = std::collections::BTreeSet::new();
        for (_, value) in fonts.iter() {
            if let Some(dict) = resolve_dict(doc, value) {
                if let Ok(Object::Name(name)) = dict.get(b"BaseFont") {
                    out.insert(String::from_utf8_lossy(name).into_owned());
                }
            }
        }
        out
    }

    fn gstate_opacities(doc: &Document, page_id: ObjectId) -> std::collections::BTreeSet<String> {
        let states = resource_category(doc, page_id, "ExtGState");
        let mut out = std::collections::BTreeSet::new();
        for (_, value) in states.iter() {
            if let Some(dict) = resolve_dict(doc, value) {
                match dict.get(b"ca") {
                    Ok(Object::Real(v)) => {
                        out.insert(format!("{v}"));
                    }
                    Ok(Object::Integer(v)) => {
                        out.insert(format!("{v}"));
                    }
                    _ => {}
                }
            }
        }
        out
    }

    fn named_font_basefonts(
        doc: &Document,
        page_id: ObjectId,
    ) -> std::collections::BTreeMap<String, String> {
        let fonts = resource_category(doc, page_id, "Font");
        let mut out = std::collections::BTreeMap::new();
        for (name, value) in fonts.iter() {
            if let Some(dict) = resolve_dict(doc, value) {
                if let Ok(Object::Name(base)) = dict.get(b"BaseFont") {
                    out.insert(
                        String::from_utf8_lossy(name).into_owned(),
                        String::from_utf8_lossy(base).into_owned(),
                    );
                }
            }
        }
        out
    }

    fn named_gstate_opacities(
        doc: &Document,
        page_id: ObjectId,
    ) -> std::collections::BTreeMap<String, String> {
        let states = resource_category(doc, page_id, "ExtGState");
        let mut out = std::collections::BTreeMap::new();
        for (name, value) in states.iter() {
            if let Some(dict) = resolve_dict(doc, value) {
                let rendered = match dict.get(b"ca") {
                    Ok(Object::Real(v)) => Some(format!("{v}")),
                    Ok(Object::Integer(v)) => Some(format!("{v}")),
                    _ => None,
                };
                if let Some(rendered) = rendered {
                    out.insert(String::from_utf8_lossy(name).into_owned(), rendered);
                }
            }
        }
        out
    }

    fn image_xobject_dims(
        doc: &Document,
        page_id: ObjectId,
    ) -> std::collections::BTreeSet<(i64, i64)> {
        let xobjects = resource_category(doc, page_id, "XObject");
        let mut out = std::collections::BTreeSet::new();
        for (_, value) in xobjects.iter() {
            let resolved = match value {
                Object::Reference(id) => doc.get_object(*id).ok(),
                other => Some(other),
            };
            if let Some(Object::Stream(stream)) = resolved {
                if stream.dict.get(b"Subtype").and_then(Object::as_name).ok()
                    == Some(b"Image".as_slice())
                {
                    let w = stream
                        .dict
                        .get(b"Width")
                        .and_then(Object::as_i64)
                        .expect("image width");
                    let h = stream
                        .dict
                        .get(b"Height")
                        .and_then(Object::as_i64)
                        .expect("image height");
                    out.insert((w, h));
                }
            }
        }
        out
    }

    fn form_xobject_contents(doc: &Document, page_id: ObjectId) -> Vec<Vec<u8>> {
        let xobjects = resource_category(doc, page_id, "XObject");
        let mut out = Vec::new();
        for (_, value) in xobjects.iter() {
            let resolved = match value {
                Object::Reference(id) => doc.get_object(*id).ok(),
                other => Some(other),
            };
            if let Some(Object::Stream(stream)) = resolved {
                if stream.dict.get(b"Subtype").and_then(Object::as_name).ok()
                    == Some(b"Form".as_slice())
                {
                    out.push(
                        stream
                            .decompressed_content()
                            .expect("form content decompresses"),
                    );
                }
            }
        }
        out.sort();
        out
    }

    #[test]
    fn second_text_stamp_does_not_overwrite_first() {
        let src = write_pdf(
            "d9-text-src",
            &razorpdf_core::test_fixtures::single_col_clean_pdf(),
        );
        let src_before = std::fs::read(&src).expect("read input");
        let out1 = temp_path("d9-text-out1", "pdf");
        stamp_text(
            &src,
            &out1,
            None,
            "FIRST11",
            72.0,
            700.0,
            18.0,
            0.0,
            0.25,
            [1.0, 0.0, 0.0],
            "Helvetica",
        )
        .expect("first stamp_text");
        let out2 = temp_path("d9-text-out2", "pdf");
        stamp_text(
            &out1,
            &out2,
            None,
            "SECOND22",
            72.0,
            600.0,
            18.0,
            0.0,
            0.75,
            [0.0, 0.0, 1.0],
            "Times-Bold",
        )
        .expect("second stamp_text");

        let doc = Document::load(&out2).expect("reload");
        let page_id = *doc.get_pages().get(&1).expect("page 1");
        // Non-vacuity baseline: the fixture page itself already carries
        // Helvetica (F1), so a bare "contains Helvetica" check proves
        // nothing — Times-Bold must be absent before the stamps.
        let src_doc = Document::load(&src).expect("reload src");
        let src_page_id = *src_doc.get_pages().get(&1).expect("src page 1");
        let baseline_fonts = font_basefonts(&src_doc, src_page_id);
        assert!(
            baseline_fonts.contains("Helvetica"),
            "fixture baseline is Helvetica (the old assertion was vacuous): {baseline_fonts:?}"
        );
        assert!(
            !baseline_fonts.contains("Times-Bold"),
            "fixture must not already carry Times-Bold: {baseline_fonts:?}"
        );
        // Observable behaviour: each stamp kept its OWN resource names.
        // Reverting the unique-name allocation makes the second stamp
        // overwrite RZPDELStampFont/RZPDELStampGS, so these exact
        // name -> value mappings (and the content ops below) fail.
        let named_fonts = named_font_basefonts(&doc, page_id);
        assert_eq!(
            named_fonts.get("RZPDELStampFont").map(String::as_str),
            Some("Helvetica"),
            "first stamp font stays under the base name: {named_fonts:?}"
        );
        assert_eq!(
            named_fonts.get("RZPDELStampFont1").map(String::as_str),
            Some("Times-Bold"),
            "second stamp font gets a distinct suffixed name: {named_fonts:?}"
        );
        let named_gs = named_gstate_opacities(&doc, page_id);
        assert_eq!(
            named_gs.get("RZPDELStampGS").map(String::as_str),
            Some("0.25"),
            "first stamp keeps opacity 0.25 under its own name: {named_gs:?}"
        );
        assert_eq!(
            named_gs.get("RZPDELStampGS1").map(String::as_str),
            Some("0.75"),
            "second stamp keeps opacity 0.75 under its own name: {named_gs:?}"
        );
        // Both stamp operations are present and reference their own
        // font/GS resources (a shared overwritten name would restyle
        // the first stamp).
        let content = page_content(&out2, 1);
        let content_text = String::from_utf8_lossy(&content).into_owned();
        for needle in [
            "/RZPDELStampGS gs",
            "/RZPDELStampGS1 gs",
            "/RZPDELStampFont 18 Tf",
            "/RZPDELStampFont1 18 Tf",
            "(FIRST11) Tj",
            "(SECOND22) Tj",
        ] {
            assert!(
                content_text.contains(needle),
                "page content must contain {needle:?}: {content_text}"
            );
        }
        // Both fonts and both opacities survive, under distinct names.
        // (The fixture page already carries its own font, so assert on the
        // stamp fonts being present rather than an exact entry count.)
        let fonts = font_basefonts(&doc, page_id);
        assert!(
            fonts.contains("Helvetica") && fonts.contains("Times-Bold"),
            "both stamp fonts remain registered: {fonts:?}"
        );
        assert_eq!(
            resource_category(&doc, page_id, "ExtGState").len(),
            2,
            "two distinct ExtGState entries expected"
        );
        assert_eq!(
            gstate_opacities(&doc, page_id),
            std::collections::BTreeSet::from(["0.25".to_string(), "0.75".to_string()]),
            "first stamp keeps opacity 0.25, second 0.75"
        );
        // Non-vacuous: both stamp texts are really on the page.
        let texts = extracted_text(&out2);
        assert!(texts[0].contains("FIRST11"), "page text: {}", texts[0]);
        assert!(texts[0].contains("SECOND22"), "page text: {}", texts[0]);
        assert_eq!(std::fs::read(&src).expect("reread input"), src_before);
        for p in [&src, &out1, &out2] {
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn image_watermark_and_text_stamps_all_coexist_on_one_page() {
        let src = write_pdf(
            "d9-combo-src",
            &razorpdf_core::test_fixtures::single_col_clean_pdf(),
        );

        let make_png = |tag: &str, w: u32, h: u32, px: image::Rgba<u8>| {
            let path = temp_path(tag, "png");
            let mut img = image::RgbaImage::new(w, h);
            for p in img.pixels_mut() {
                *p = px;
            }
            image::DynamicImage::ImageRgba8(img)
                .save(&path)
                .expect("write png");
            assert!(
                std::fs::read(&path).expect("png bytes").len() > 20,
                "png fixture non-trivial"
            );
            path
        };
        let img1 = make_png("d9-img1", 3, 2, image::Rgba([255, 0, 0, 255]));
        let img2 = make_png("d9-img2", 5, 4, image::Rgba([0, 255, 0, 255]));

        // Two image stamps: both XObject entries (and both opacities) survive.
        let o1 = temp_path("d9-combo-o1", "pdf");
        stamp_image(&src, &o1, None, &img1, 100.0, 600.0, 60.0, 40.0, 0.8).expect("stamp image 1");
        let o2 = temp_path("d9-combo-o2", "pdf");
        stamp_image(&o1, &o2, None, &img2, 200.0, 500.0, 80.0, 50.0, 0.4).expect("stamp image 2");
        {
            let doc = Document::load(&o2).expect("reload o2");
            let page_id = *doc.get_pages().get(&1).expect("page 1");
            assert_eq!(
                image_xobject_dims(&doc, page_id),
                std::collections::BTreeSet::from([(3, 2), (5, 4)]),
                "both stamped images remain registered"
            );
            assert_eq!(
                gstate_opacities(&doc, page_id),
                std::collections::BTreeSet::from(["0.4".to_string(), "0.8".to_string()]),
                "both image-stamp opacities remain registered"
            );
        }

        // Two watermarks: both form XObjects survive, with distinct content.
        let stamp_a = stamp_fixture_with_orphan("d9-wm-stamp-a");
        let o3 = temp_path("d9-combo-o3", "pdf");
        watermark(&o2, &o3, &stamp_a, false).expect("watermark A");
        let stamp_b = write_pdf(
            "d9-wm-stamp-b",
            &razorpdf_core::test_fixtures::single_col_clean_pdf(),
        );
        let o4 = temp_path("d9-combo-o4", "pdf");
        watermark(&o3, &o4, &stamp_b, false).expect("watermark B");
        let forms_before_text;
        {
            let doc = Document::load(&o4).expect("reload o4");
            let page_id = *doc.get_pages().get(&1).expect("page 1");
            forms_before_text = form_xobject_contents(&doc, page_id);
            assert_eq!(forms_before_text.len(), 2, "two watermark forms");
            assert!(
                forms_before_text
                    .iter()
                    .any(|c| c.windows(4).any(|w| w == b"(WM)")),
                "first watermark form (WM) still present: {:?}",
                forms_before_text
                    .iter()
                    .map(|c| String::from_utf8_lossy(c).into_owned())
                    .collect::<Vec<_>>()
            );
            assert_eq!(
                image_xobject_dims(&doc, page_id),
                std::collections::BTreeSet::from([(3, 2), (5, 4)]),
                "image stamps untouched by watermarks"
            );
        }

        // A text stamp on top: font/GS added, images and forms untouched.
        let o5 = temp_path("d9-combo-o5", "pdf");
        stamp_text(
            &o4, &o5, None, "COMBO99", 72.0, 650.0, 14.0, 0.0, 0.6, [0.0; 3], "Courier",
        )
        .expect("stamp text combo");
        {
            let doc = Document::load(&o5).expect("reload o5");
            let page_id = *doc.get_pages().get(&1).expect("page 1");
            assert!(
                font_basefonts(&doc, page_id).contains("Courier"),
                "text-stamp font registered: {:?}",
                font_basefonts(&doc, page_id)
            );
            assert_eq!(
                gstate_opacities(&doc, page_id),
                std::collections::BTreeSet::from([
                    "0.4".to_string(),
                    "0.6".to_string(),
                    "0.8".to_string()
                ]),
                "all three stamp opacities coexist"
            );
            assert_eq!(
                image_xobject_dims(&doc, page_id),
                std::collections::BTreeSet::from([(3, 2), (5, 4)])
            );
            assert_eq!(
                form_xobject_contents(&doc, page_id),
                forms_before_text,
                "watermark forms untouched by the text stamp"
            );
            assert_eq!(
                resource_category(&doc, page_id, "XObject").len(),
                4,
                "2 image + 2 form XObjects"
            );
        }
        let texts = extracted_text(&o5);
        assert!(texts[0].contains("COMBO99"), "page text: {}", texts[0]);

        for p in [
            &src, &img1, &img2, &o1, &o2, &o3, &o4, &o5, &stamp_a, &stamp_b,
        ] {
            let _ = std::fs::remove_file(p);
        }
    }

    // --- D20: self-referential stamp /Contents must error, not abort ---

    /// One-page stamp PDF whose `/Contents` is an array object that
    /// references itself (the D20 hostile shape).
    fn stamp_fixture_self_referential_contents(tag: &str) -> PathBuf {
        let mut doc = Document::with_version("1.7");
        let mut font = Dictionary::new();
        font.set("Type", Object::Name(b"Font".to_vec()));
        font.set("Subtype", Object::Name(b"Type1".to_vec()));
        font.set("BaseFont", Object::Name(b"Helvetica".to_vec()));
        let font_id = doc.add_object(Object::Dictionary(font));
        let content_id =
            crate::add_stream_object(&mut doc, Dictionary::new(), b"BT (WM) Tj ET\n".to_vec());
        // Placeholder array object, then make it reference itself.
        let arr_id = doc.add_object(Object::Array(vec![Object::Reference(content_id)]));
        if let Ok(Object::Array(items)) = doc.get_object_mut(arr_id) {
            items.push(Object::Reference(arr_id));
        }
        let mut pages = Dictionary::new();
        pages.set("Type", Object::Name(b"Pages".to_vec()));
        pages.set("Count", Object::Integer(1));
        let pages_id = doc.add_object(Object::Dictionary(pages));
        let mut fonts = Dictionary::new();
        fonts.set("F1", Object::Reference(font_id));
        let mut resources = Dictionary::new();
        resources.set("Font", Object::Dictionary(fonts));
        let mut page = Dictionary::new();
        page.set("Type", Object::Name(b"Page".to_vec()));
        page.set("Parent", Object::Reference(pages_id));
        page.set(
            "MediaBox",
            Object::Array(vec![
                Object::Integer(0),
                Object::Integer(0),
                Object::Integer(612),
                Object::Integer(792),
            ]),
        );
        page.set("Contents", Object::Reference(arr_id));
        page.set("Resources", Object::Dictionary(resources));
        let page_id = doc.add_object(Object::Dictionary(page));
        if let Ok(Object::Dictionary(pages_dict)) = doc.get_object_mut(pages_id) {
            pages_dict.set("Kids", Object::Array(vec![Object::Reference(page_id)]));
        }
        let mut catalog = Dictionary::new();
        catalog.set("Type", Object::Name(b"Catalog".to_vec()));
        catalog.set("Pages", Object::Reference(pages_id));
        let catalog_id = doc.add_object(Object::Dictionary(catalog));
        doc.trailer.set("Root", Object::Reference(catalog_id));
        let path = temp_path(tag, "pdf");
        doc.save(&path)
            .expect("write self-referential stamp fixture");
        path
    }

    #[test]
    fn watermark_self_referential_stamp_contents_returns_budget_error() {
        let src = write_pdf(
            "d20-src",
            &razorpdf_core::test_fixtures::single_col_clean_pdf(),
        );
        let stamp = stamp_fixture_self_referential_contents("d20-stamp");
        // Non-vacuity: the fixture really loads and its page /Contents
        // really is the self-referencing array.
        let stamp_doc = Document::load(&stamp).expect("reload self-referential stamp");
        let stamp_page_id = *stamp_doc.get_pages().get(&1).expect("stamp page 1");
        let contents_ref = stamp_doc
            .get_dictionary(stamp_page_id)
            .expect("stamp page dict")
            .get(b"Contents")
            .expect("stamp Contents")
            .as_reference()
            .expect("Contents is an indirect array");
        match stamp_doc.get_object(contents_ref).expect("contents array") {
            Object::Array(items) => assert!(
                items
                    .iter()
                    .any(|item| item.as_reference().ok() == Some(contents_ref)),
                "fixture /Contents array must reference itself: {items:?}"
            ),
            other => panic!("fixture /Contents must be an array, got {other:?}"),
        }

        let out = temp_path("d20-out", "pdf");
        let err = watermark(&src, &out, &stamp, false)
            .expect_err("self-referential /Contents must return a typed error, not abort");
        assert!(
            matches!(err, EditError::ContentExpansionTooLarge { limit } if limit == crate::MAX_EXPANDED_CONTENT_REFS),
            "expected the content-expansion budget error, got {err:?}"
        );
        assert!(!out.exists(), "no output on rejected watermark");
        for p in [&src, &stamp] {
            let _ = std::fs::remove_file(p);
        }
    }

    // --- Stamp /Contents byte budget: DAG-shared streams multiply bytes ---

    /// One-page stamp PDF whose `/Contents` is a doubling DAG: `depth`
    /// array levels, each referencing the next level (or the single
    /// shared content stream at the leaves) twice. Expanding it visits
    /// ~2^(depth+1) nodes but appends the stream `2^depth` times.
    fn stamp_fixture_doubling_dag_contents(
        tag: &str,
        stream_bytes: &[u8],
        depth: usize,
    ) -> PathBuf {
        let mut doc = Document::with_version("1.7");
        let mut font = Dictionary::new();
        font.set("Type", Object::Name(b"Font".to_vec()));
        font.set("Subtype", Object::Name(b"Type1".to_vec()));
        font.set("BaseFont", Object::Name(b"Helvetica".to_vec()));
        let font_id = doc.add_object(Object::Dictionary(font));
        let content_id =
            crate::add_stream_object(&mut doc, Dictionary::new(), stream_bytes.to_vec());
        let mut current = content_id;
        for _ in 0..depth {
            current = doc.add_object(Object::Array(vec![
                Object::Reference(current),
                Object::Reference(current),
            ]));
        }
        let mut pages = Dictionary::new();
        pages.set("Type", Object::Name(b"Pages".to_vec()));
        pages.set("Count", Object::Integer(1));
        let pages_id = doc.add_object(Object::Dictionary(pages));
        let mut fonts = Dictionary::new();
        fonts.set("F1", Object::Reference(font_id));
        let mut resources = Dictionary::new();
        resources.set("Font", Object::Dictionary(fonts));
        let mut page = Dictionary::new();
        page.set("Type", Object::Name(b"Page".to_vec()));
        page.set("Parent", Object::Reference(pages_id));
        page.set(
            "MediaBox",
            Object::Array(vec![
                Object::Integer(0),
                Object::Integer(0),
                Object::Integer(612),
                Object::Integer(792),
            ]),
        );
        page.set("Contents", Object::Reference(current));
        page.set("Resources", Object::Dictionary(resources));
        let page_id = doc.add_object(Object::Dictionary(page));
        if let Ok(Object::Dictionary(pages_dict)) = doc.get_object_mut(pages_id) {
            pages_dict.set("Kids", Object::Array(vec![Object::Reference(page_id)]));
        }
        let mut catalog = Dictionary::new();
        catalog.set("Type", Object::Name(b"Catalog".to_vec()));
        catalog.set("Pages", Object::Reference(pages_id));
        let catalog_id = doc.add_object(Object::Dictionary(catalog));
        doc.trailer.set("Root", Object::Reference(catalog_id));
        let path = temp_path(tag, "pdf");
        doc.save(&path).expect("write doubling-DAG stamp fixture");
        path
    }

    #[test]
    fn watermark_doubling_dag_stamp_contents_over_byte_budget_returns_error() {
        let src = write_pdf(
            "dagbytes-src",
            &razorpdf_core::test_fixtures::single_col_clean_pdf(),
        );
        // Depth 12 over one 256 KiB stream: 4096 leaves, ~8k visits
        // (well under the 100k visit budget) but 4096 * 256 KiB = 1 GiB
        // of collected bytes. The byte cap must trip first, after
        // ~cap/stream_len leaves, so the fixture stays light.
        let depth = 12usize;
        let stream_len = 256 * 1024usize;
        let leaves = 1usize << depth;
        assert!(
            leaves * 2 < crate::MAX_EXPANDED_CONTENT_REFS,
            "fixture visits must stay under the visit budget"
        );
        assert!(
            leaves * stream_len > MAX_STAMP_CONTENT_BYTES,
            "fixture bytes must exceed the byte budget"
        );
        let chunk = b"BT (WM) Tj ET\n";
        let mut stream_bytes = Vec::with_capacity(stream_len);
        while stream_bytes.len() < stream_len {
            stream_bytes.extend_from_slice(chunk);
        }
        stream_bytes.truncate(stream_len);
        let stamp = stamp_fixture_doubling_dag_contents("dagbytes-stamp", &stream_bytes, depth);

        let out = temp_path("dagbytes-out", "pdf");
        let err = watermark(&src, &out, &stamp, false)
            .expect_err("over-byte-budget DAG stamp must return a typed error");
        assert!(
            matches!(err, EditError::ContentExpansionTooLarge { limit } if limit == MAX_STAMP_CONTENT_BYTES),
            "expected the stamp byte-budget error, got {err:?}"
        );
        assert!(!out.exists(), "no output on rejected watermark");

        // Sibling reuse under the cap still expands faithfully: depth 2
        // over a tiny stream appends it 4 times and watermarks Ok.
        let small_stream = b"BT (WM) Tj ET\n";
        let small_stamp =
            stamp_fixture_doubling_dag_contents("dagbytes-small-stamp", small_stream, 2);
        let small_out = temp_path("dagbytes-small-out", "pdf");
        watermark(&src, &small_out, &small_stamp, false).expect("small DAG stamp watermarks");
        let doc = Document::load(&small_out).expect("reload small-DAG output");
        let page_id = *doc.get_pages().get(&1).expect("page 1");
        let forms = form_xobject_contents(&doc, page_id);
        assert_eq!(forms.len(), 1, "one watermark form: {forms:?}");
        assert_eq!(
            forms[0].len(),
            4 * (small_stream.len() + 1),
            "shared stream expands once per leaf under the cap"
        );
        for p in [&src, &stamp, &small_stamp, &small_out] {
            let _ = std::fs::remove_file(p);
        }
    }

    // --- D23: oversized image headers rejected before decode ---

    fn crc32_ieee(bytes: &[u8]) -> u32 {
        let mut crc: u32 = 0xFFFF_FFFF;
        for &byte in bytes {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
        !crc
    }

    /// A tiny real PNG whose IHDR is patched to claim `w`x`h`: the file
    /// stays a few dozen bytes while the header advertises a huge image.
    fn oversized_png(tag: &str, w: u32, h: u32) -> PathBuf {
        let path = temp_path(tag, "png");
        let mut rgba = image::RgbaImage::new(3, 2);
        for p in rgba.pixels_mut() {
            *p = image::Rgba([255, 0, 0, 255]);
        }
        image::DynamicImage::ImageRgba8(rgba)
            .save(&path)
            .expect("write base png");
        let mut bytes = std::fs::read(&path).expect("read base png");
        assert_eq!(&bytes[12..16], b"IHDR", "first chunk must be IHDR");
        bytes[16..20].copy_from_slice(&w.to_be_bytes());
        bytes[20..24].copy_from_slice(&h.to_be_bytes());
        let crc = crc32_ieee(&bytes[12..29]);
        bytes[29..33].copy_from_slice(&crc.to_be_bytes());
        std::fs::write(&path, &bytes).expect("write patched png");
        // Hostile property: claimed pixels dwarf the file size.
        assert!(
            bytes.len() < 1024,
            "patched png stays tiny, got {} bytes",
            bytes.len()
        );
        assert!(
            u64::from(w) * u64::from(h) > 67_108_864,
            "claimed {w}x{h} must exceed the pixel cap"
        );
        path
    }

    /// Minimal JPEG header (SOI + APP0 + SOF0 + EOI) claiming `w`x`h` —
    /// no entropy data at all.
    fn oversized_jpeg(tag: &str, w: u16, h: u16) -> PathBuf {
        let mut bytes: Vec<u8> = vec![0xFF, 0xD8];
        // APP0/JFIF segment, length 16 including the length field.
        bytes.extend_from_slice(&[0xFF, 0xE0, 0x00, 0x10]);
        bytes.extend_from_slice(b"JFIF\x00\x01\x01\x00\x00\x01\x00\x01\x00\x00");
        // SOF0 segment, length 17: precision, height, width, 3 components.
        bytes.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x11, 0x08]);
        bytes.extend_from_slice(&h.to_be_bytes());
        bytes.extend_from_slice(&w.to_be_bytes());
        bytes.extend_from_slice(&[0x03, 0x01, 0x22, 0x00, 0x02, 0x11, 0x01, 0x03, 0x11, 0x01]);
        // SOS segment (length 12 = 6 + 2*3 components) so the decoder
        // stops header parsing at the scan start, then a few scan bytes.
        bytes.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x0C, 0x03]);
        bytes.extend_from_slice(&[0x01, 0x00, 0x02, 0x11, 0x03, 0x11, 0x00, 0x3F, 0x00]);
        bytes.extend_from_slice(&[0x00, 0x11, 0x22]);
        bytes.extend_from_slice(&[0xFF, 0xD9]);
        assert!(
            u64::from(w) * u64::from(h) > 67_108_864,
            "claimed {w}x{h} must exceed the pixel cap"
        );
        let path = temp_path(tag, "jpg");
        std::fs::write(&path, &bytes).expect("write oversized jpeg header");
        path
    }

    #[test]
    fn stamp_image_rejects_oversized_header_before_decode() {
        let src = write_pdf(
            "d23-src",
            &razorpdf_core::test_fixtures::single_col_clean_pdf(),
        );
        // PNG: 9000x9000 claimed (81M px > 67,108,864 cap), tiny file.
        let img_path = oversized_png("d23-png", 9000, 9000);
        let out = temp_path("d23-png-out", "pdf");
        let err = stamp_image(&src, &out, None, &img_path, 10.0, 10.0, 50.0, 40.0, 1.0)
            .expect_err("oversized PNG header must be rejected by the pixel budget");
        assert!(matches!(err, EditError::Image { .. }), "{err:?}");
        let reason = err.to_string();
        assert!(
            reason.contains("9000x9000") && reason.contains("pixel"),
            "error must name the dimensions and the pixel budget: {reason}"
        );
        assert!(!out.exists(), "no output on rejected image stamp");

        // JPEG: SOF0 claims 60000x60000 (3.6B px), header-only file.
        let jpg_path = oversized_jpeg("d23-jpg", 60000, 60000);
        let out_jpg = temp_path("d23-jpg-out", "pdf");
        let err = stamp_image(&src, &out_jpg, None, &jpg_path, 10.0, 10.0, 50.0, 40.0, 1.0)
            .expect_err("oversized JPEG header must be rejected by the pixel budget");
        assert!(matches!(err, EditError::Image { .. }), "{err:?}");
        let reason = err.to_string();
        assert!(
            reason.contains("60000x60000") && reason.contains("pixel"),
            "error must name the dimensions and the pixel budget: {reason}"
        );
        assert!(!out_jpg.exists(), "no output on rejected image stamp");
        for p in [&src, &img_path, &jpg_path] {
            let _ = std::fs::remove_file(p);
        }
    }
}
