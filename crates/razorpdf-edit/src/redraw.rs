//! VLM page redraw: render a page, ask an image-capable
//! OpenAI-compatible endpoint to redraw it, replace the page with the
//! returned image, and (when tesseract is on PATH) re-hydrate an
//! invisible OCR text layer from the RETURNED image.
//!
//! Redraw requires a REAL raster (poppler `pdftoppm`): the synthetic
//! canvas draws text as grey bars the model cannot read, so there is
//! deliberately no synthetic fallback here — a rasterization failure
//! is a typed error naming the cause and nothing is written.
//!
//! Experimental and off by default: `config.image_response` must be
//! explicitly true (the endpoint is declared image-capable), otherwise
//! a typed error names that requirement instead of silently calling a
//! text-only endpoint. The input file is never modified.

use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use base64::Engine as _;
use lopdf::{Dictionary, Object};
use serde::Serialize;

use crate::{
    add_stream_object, escape_pdf_literal, fmt_num, load, page_box, rect_from_object, save,
    winansi_bytes, EditError,
};

/// Resource name of the redrawn page image XObject.
const REDRAW_IMAGE_NAME: &[u8] = b"RZPDRRedrawImg";
/// Resource name of the invisible OCR text font.
const OCR_FONT_NAME: &[u8] = b"RZPDRRedrawFont";
/// Decoded-pixel budget for a redrawn page image (8k x 8k guard,
/// mirroring core's embedded-image budget).
const MAX_IMAGE_PIXELS: u64 = 67_108_864;
/// Hard cap on OCR words drawn (bbox-driven loop stays bounded).
const MAX_OCR_WORDS: usize = 10_000;
/// Tesseract TSV stdout budget; larger output is skipped, not parsed.
const MAX_OCR_OUTPUT_BYTES: usize = 32 * 1024 * 1024;
/// Tesseract stderr budget for the temp-file redirect; a child that
/// spews past this is killed/skipped instead of filling the disk.
const MAX_OCR_STDERR_BYTES: u64 = 16 * 1024 * 1024;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Configuration for [`redraw_page`].
#[derive(Debug, Clone, PartialEq)]
pub struct RedrawConfig {
    /// Chat-completions endpoint URL (falls back to `RAZORPDF_VLM_URL` /
    /// `OPENAI_BASE_URL` via the core provider when `None`).
    pub vlm_url: Option<String>,
    /// Model id (falls back to `RAZORPDF_VLM_MODEL` / core default).
    pub vlm_model: Option<String>,
    /// API key (falls back to `OPENAI_API_KEY`).
    pub api_key: Option<String>,
    /// The endpoint is declared able to return an image from chat
    /// completions. Must be `true` or redraw refuses to call it.
    pub image_response: bool,
    /// Re-hydrate an invisible text layer with tesseract when present.
    pub ocr: bool,
    /// Render DPI for the page image sent to the endpoint (clamped to
    /// 600). `render_dpi` of 0 is rejected before any call.
    pub dpi: u32,
    /// Per-request HTTP timeout in seconds (0 behaves as 1).
    pub timeout_secs: u64,
    /// Tesseract binary path/name. `tesseract` by default, seeded from
    /// `RAZORPDF_TESSERACT_PATH` (mirroring core's `VlmConfig`), and
    /// re-resolved from that env var at call time when this is still
    /// the plain `tesseract` sentinel. Any other explicit value wins.
    pub tesseract_path: String,
}

impl Default for RedrawConfig {
    fn default() -> Self {
        Self {
            vlm_url: None,
            vlm_model: None,
            api_key: None,
            image_response: false,
            ocr: true,
            dpi: 150,
            timeout_secs: 180,
            tesseract_path: std::env::var("RAZORPDF_TESSERACT_PATH")
                .ok()
                .filter(|v| !v.trim().is_empty())
                .unwrap_or_else(|| "tesseract".to_string()),
        }
    }
}

/// Report returned by [`redraw_page`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RedrawReport {
    /// Output path written.
    pub output: PathBuf,
    /// 1-based page that was redrawn.
    pub page: usize,
    /// OCR outcome: `applied`, `skipped`, or `disabled`.
    pub ocr: String,
    /// Human-readable OCR detail (word count, or the skip reason).
    pub ocr_detail: Option<String>,
    /// Coded byte length of the image returned by the endpoint.
    pub image_bytes: usize,
    /// Pixel width of the returned image.
    pub width_px: u32,
    /// Pixel height of the returned image.
    pub height_px: u32,
}

/// One tesseract word in PDF points (page box origin, y up).
#[derive(Debug, Clone, PartialEq)]
struct OcrWord {
    text: String,
    x: f64,
    baseline_y: f64,
    size: f64,
}

/// Rasterizer seam: `(pdf bytes, extracted page, dpi) -> RGB raster`.
/// `None` means no real raster could be produced.
type Rasterizer<'a> =
    &'a dyn Fn(&[u8], &razorpdf_core::models::RawPageElements, u32) -> Option<image::RgbImage>;

/// Redraw `page` (1-based) in `input` per `instruction`, writing `out`.
///
/// Renders the page with a REAL rasterizer (`pdftoppm` via core's
/// `render_page_via_pdftoppm`; there is no synthetic-canvas fallback —
/// if rasterization fails this is [`EditError::Redraw`] naming the
/// cause and no output is written), sends image + instruction to the
/// configured image-response endpoint via core's
/// [`HttpVlmProvider`](razorpdf_core::vlm::HttpVlmProvider)
/// (`complete_image_edit`), replaces the page content with the returned
/// image scaled to the page's display box (a `/Rotate`d page's box is
/// swapped and `/Rotate` is cleared, because `pdftoppm` output already
/// has the rotation applied; annotation `/Rect`s are remapped into the
/// new display coordinates to match), with the page's `/Resources`
/// replaced by only the new image (and OCR font, when words are
/// drawn) so the old page's images/forms/fonts do not survive, and
/// draws an invisible OCR text layer
/// OCR'd from the RETURNED image when `config.ocr` and tesseract is
/// available. Failures at the endpoint, in decoding its response, or
/// for a non-image response are [`EditError::Redraw`] naming the cause;
/// no output is written then.
pub async fn redraw_page(
    input: &Path,
    out: &Path,
    page: usize,
    instruction: &str,
    config: &RedrawConfig,
) -> Result<RedrawReport, EditError> {
    redraw_page_inner(input, out, page, instruction, config, &|pdf, page, dpi| {
        razorpdf_core::vlm::cropper::render_page_via_pdftoppm(pdf, page.page_index, dpi)
    })
    .await
}

async fn redraw_page_inner(
    input: &Path,
    out: &Path,
    page: usize,
    instruction: &str,
    config: &RedrawConfig,
    rasterize: Rasterizer<'_>,
) -> Result<RedrawReport, EditError> {
    if instruction.trim().is_empty() {
        return Err(EditError::InvalidRedraw {
            reason: "instruction must not be empty".to_string(),
        });
    }
    if page == 0 {
        return Err(EditError::InvalidRedraw {
            reason: "page is 1-based; 0 is not a page".to_string(),
        });
    }
    if config.dpi == 0 {
        return Err(EditError::InvalidRedraw {
            reason: "dpi must be at least 1".to_string(),
        });
    }
    if !config.image_response {
        return Err(EditError::InvalidRedraw {
            reason: "the VLM endpoint is not marked image-response capable; \
                     set image_response=true (--image-response) only for endpoints \
                     that return an image from chat completions"
                .to_string(),
        });
    }
    let dpi = config.dpi.min(600);

    let bytes = std::fs::read(input).map_err(|source| EditError::Io {
        path: input.to_path_buf(),
        source,
    })?;
    let mut doc = load(input)?;
    let total = doc.get_pages().len();
    if total == 0 {
        return Err(EditError::NoPages {
            path: input.to_path_buf(),
        });
    }
    if page > total {
        return Err(EditError::PageRangeOutOfRange {
            token: page.to_string(),
            page_count: total,
        });
    }
    let page_id = doc.get_pages()[&(page as u32)];
    let page_box = page_box(&doc, page_id);
    let rotate = crate::effective_rotate(&doc, page_id);
    let display_box =
        display_box_for_rotation(&page_box, rotate).ok_or_else(|| EditError::Redraw {
            path: input.to_path_buf(),
            reason: format!(
                "page {page} has unsupported /Rotate {rotate} degrees \
                 (must be a multiple of 90); refusing to redraw it double-rotated"
            ),
        })?;

    // Render the page to a REAL raster (pdftoppm). No synthetic-canvas
    // fallback: grey bars would send the model a page it cannot read.
    let pages = razorpdf_core::extractor::extract_document(&bytes, &input.to_string_lossy())
        .map_err(|e| EditError::Extract {
            path: input.to_path_buf(),
            reason: e.to_string(),
        })?;
    let page_elements = pages.get(page - 1).ok_or_else(|| EditError::Redraw {
        path: input.to_path_buf(),
        reason: format!("page {page} missing from extraction"),
    })?;
    let canvas = rasterize(&bytes, page_elements, dpi).ok_or_else(|| EditError::Redraw {
        path: input.to_path_buf(),
        reason: format!(
            "cannot rasterize page {page}: redraw requires a real raster \
             via pdftoppm (poppler), which is missing or failed; \
             the synthetic-canvas fallback is disabled for redraw \
             because it draws text as grey bars the model cannot read"
        ),
    })?;
    let mut png: Vec<u8> = Vec::new();
    image::DynamicImage::ImageRgb8(canvas)
        .write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
        .map_err(|e| EditError::Redraw {
            path: input.to_path_buf(),
            reason: format!("cannot encode rendered page as PNG: {e}"),
        })?;
    let data_uri = format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(&png)
    );

    // Call the image-capable endpoint through the shared core transport.
    let mut vlm_config = razorpdf_core::VlmConfig::default();
    if let Some(url) = &config.vlm_url {
        vlm_config.url = Some(url.clone());
    }
    if let Some(model) = &config.vlm_model {
        vlm_config.model = model.clone();
    }
    if let Some(key) = &config.api_key {
        vlm_config.api_key = Some(key.clone());
    }
    vlm_config.timeout_secs = config.timeout_secs;
    vlm_config.enable_vlm_cache = false;
    let provider =
        razorpdf_core::vlm::HttpVlmProvider::new(vlm_config).map_err(|e| EditError::Redraw {
            path: input.to_path_buf(),
            reason: e.to_string(),
        })?;
    let image_bytes = provider
        .complete_image_edit(&data_uri, instruction)
        .await
        .map_err(|e| EditError::Redraw {
            path: input.to_path_buf(),
            reason: e.to_string(),
        })?;

    // Budget-guard the returned image header before decoding anything:
    // a hostile header must be rejected without allocating its pixels.
    if let Some((width_px, height_px)) = header_dimensions(&image_bytes) {
        if width_px == 0
            || height_px == 0
            || u64::from(width_px) * u64::from(height_px) > MAX_IMAGE_PIXELS
        {
            return Err(EditError::Redraw {
                path: input.to_path_buf(),
                reason: format!(
                    "VLM returned image has unacceptable dimensions {width_px}x{height_px}"
                ),
            });
        }
    }
    let decoded = image::load_from_memory(&image_bytes).map_err(|e| EditError::Redraw {
        path: input.to_path_buf(),
        reason: format!("VLM returned bytes that are not a decodable image: {e}"),
    })?;
    let (width_px, height_px) = (decoded.width(), decoded.height());
    if width_px == 0
        || height_px == 0
        || u64::from(width_px) * u64::from(height_px) > MAX_IMAGE_PIXELS
    {
        return Err(EditError::Redraw {
            path: input.to_path_buf(),
            reason: format!(
                "VLM returned image has unacceptable dimensions {width_px}x{height_px}"
            ),
        });
    }

    // OCR (best effort): outcome is reported, never fatal. OCR runs on
    // the RETURNED image (re-encoded as PNG), never the original
    // render — otherwise the old text stays searchable under the new
    // picture. Coordinates scale by the returned image's pixel size
    // against the display box.
    let (ocr_status, ocr_detail, words) = if !config.ocr {
        (
            "disabled".to_string(),
            Some("ocr disabled in config (--no-ocr)".to_string()),
            Vec::new(),
        )
    } else {
        let binary = resolve_tesseract_binary(
            &config.tesseract_path,
            std::env::var("RAZORPDF_TESSERACT_PATH").ok().as_deref(),
        );
        let timeout = Duration::from_secs(config.timeout_secs.max(1));
        let ocr_result = match encode_png(&decoded) {
            Ok(returned_png) => ocr_page(
                &returned_png,
                &binary,
                timeout,
                &display_box,
                width_px,
                height_px,
            ),
            Err(reason) => Err(reason),
        };
        match ocr_result {
            Ok(words) if !words.is_empty() => {
                let n = words.len();
                (
                    "applied".to_string(),
                    Some(format!("{n} word(s) from tesseract")),
                    words,
                )
            }
            Ok(_) => (
                "skipped".to_string(),
                Some("tesseract produced no words".to_string()),
                Vec::new(),
            ),
            Err(reason) => ("skipped".to_string(), Some(reason), Vec::new()),
        }
    };

    // Build the replacement image XObject (RGB + optional SMask alpha).
    let rgba = decoded.to_rgba8();
    let has_alpha = rgba.pixels().any(|p| p[3] < 255);
    let mut smask_ref = None;
    if has_alpha {
        let mut mask: Vec<u8> = Vec::with_capacity((width_px * height_px) as usize);
        for pixel in rgba.pixels() {
            mask.push(pixel[3]);
        }
        let mut mask_dict = Dictionary::new();
        mask_dict.set("Type", Object::Name(b"XObject".to_vec()));
        mask_dict.set("Subtype", Object::Name(b"Image".to_vec()));
        mask_dict.set("Width", Object::Integer(i64::from(width_px)));
        mask_dict.set("Height", Object::Integer(i64::from(height_px)));
        mask_dict.set("ColorSpace", Object::Name(b"DeviceGray".to_vec()));
        mask_dict.set("BitsPerComponent", Object::Integer(8));
        smask_ref = Some(add_stream_object(&mut doc, mask_dict, mask));
    }
    let mut rgb: Vec<u8> = Vec::with_capacity((width_px * height_px * 3) as usize);
    for pixel in rgba.pixels() {
        rgb.extend_from_slice(&pixel.0[..3]);
    }
    let mut img_dict = Dictionary::new();
    img_dict.set("Type", Object::Name(b"XObject".to_vec()));
    img_dict.set("Subtype", Object::Name(b"Image".to_vec()));
    img_dict.set("Width", Object::Integer(i64::from(width_px)));
    img_dict.set("Height", Object::Integer(i64::from(height_px)));
    img_dict.set("ColorSpace", Object::Name(b"DeviceRGB".to_vec()));
    img_dict.set("BitsPerComponent", Object::Integer(8));
    if let Some(mask_id) = smask_ref {
        img_dict.set("SMask", Object::Reference(mask_id));
    }
    let img_id = add_stream_object(&mut doc, img_dict, rgb);

    let (box_w, box_h) = (
        display_box[2] - display_box[0],
        display_box[3] - display_box[1],
    );
    let mut content = format!(
        "q {} 0 0 {} {} {} cm /{} Do Q\n",
        fmt_num(box_w),
        fmt_num(box_h),
        fmt_num(display_box[0]),
        fmt_num(display_box[1]),
        String::from_utf8_lossy(REDRAW_IMAGE_NAME),
    )
    .into_bytes();
    if !words.is_empty() {
        content.extend_from_slice(&ocr_content(&words));
    }

    // Replace — never merge into — the page's `/Resources` (N12).
    // The redrawn page's content is only the returned image plus the
    // optional invisible OCR layer, so the old page's images, Form
    // XObjects (including any text drawn inside them) and fonts must
    // not survive in the output. Setting a fresh dictionary on the
    // page itself also severs a `/Resources` dict shared with other
    // pages: those pages keep their own resources untouched.
    let mut xobjects = Dictionary::new();
    xobjects.set(REDRAW_IMAGE_NAME, Object::Reference(img_id));
    let mut resources = Dictionary::new();
    resources.set("XObject", Object::Dictionary(xobjects));
    if !words.is_empty() {
        let mut font_dict = Dictionary::new();
        font_dict.set("Type", Object::Name(b"Font".to_vec()));
        font_dict.set("Subtype", Object::Name(b"Type1".to_vec()));
        font_dict.set("BaseFont", Object::Name(b"Helvetica".to_vec()));
        font_dict.set("Encoding", Object::Name(b"WinAnsiEncoding".to_vec()));
        let font_id = doc.add_object(Object::Dictionary(font_dict));
        let mut fonts = Dictionary::new();
        fonts.set(OCR_FONT_NAME, Object::Reference(font_id));
        resources.set("Font", Object::Dictionary(fonts));
    }
    let content_id = add_stream_object(&mut doc, Dictionary::new(), content);
    if rotate.rem_euclid(360) != 0 {
        // `/Rotate` is cleared below and the box swapped to the
        // display box, so annotation rectangles must move into the
        // new coordinate space too (N14) or links/widgets land in
        // the wrong place (or off-page) in the redrawn file.
        remap_annotation_rects(&mut doc, page_id, &page_box, rotate);
    }
    if let Ok(dict) = doc.get_dictionary_mut(page_id) {
        dict.set("Contents", Object::Reference(content_id));
        dict.set("Resources", Object::Dictionary(resources));
        if rotate.rem_euclid(360) != 0 {
            // `pdftoppm` already applied /Rotate to the raster (and the
            // returned image derives from it); keeping /Rotate would
            // rotate the placement a second time. Clear it on the page
            // itself (overriding any inherited value) and, for
            // 90/270, swap MediaBox/CropBox to the display box so the
            // upright placement fills the displayed page exactly.
            dict.set("Rotate", Object::Integer(0));
            if display_box != page_box {
                dict.set("MediaBox", box_array_object(&display_box));
                dict.set("CropBox", box_array_object(&display_box));
            }
        }
    }
    // The replacement `/Contents` + `/Resources` make the old page
    // content and resources unreachable from this page; prune them so
    // the output does not carry the replaced page twice. Objects
    // still referenced elsewhere (an annotation appearance with its
    // own resources, or another page sharing the old resources) are
    // legitimately kept by the prune.
    doc.prune_objects();
    save(&mut doc, out)?;
    Ok(RedrawReport {
        output: out.to_path_buf(),
        page,
        ocr: ocr_status,
        ocr_detail,
        image_bytes: image_bytes.len(),
        width_px,
        height_px,
    })
}

/// Header-only dimensions of an encoded image (no pixel decode), so a
/// claimed-oversized image is rejected before any allocation. `None`
/// when the format/header cannot be read — the full decode below then
/// reports the decodability error as before.
fn header_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?
        .into_dimensions()
        .ok()
}

/// Invisible (rendering mode 3) OCR layer content for `words`.
fn ocr_content(words: &[OcrWord]) -> Vec<u8> {
    let mut out: Vec<u8> = b"q\n".to_vec();
    for word in words {
        let mut line = format!(
            "BT /{} {} Tf 3 Tr 1 0 0 1 {} {} Tm (",
            String::from_utf8_lossy(OCR_FONT_NAME),
            fmt_num(word.size),
            fmt_num(word.x),
            fmt_num(word.baseline_y),
        )
        .into_bytes();
        line.extend_from_slice(&escape_pdf_literal(&winansi_bytes(&word.text)));
        line.extend_from_slice(b") Tj ET\n");
        out.extend_from_slice(&line);
    }
    out.extend_from_slice(b"Q\n");
    out
}

/// Display box for a page with effective `/Rotate` `rotate` degrees.
///
/// `pdftoppm` output already has the rotation applied, so the page
/// the image fills is the rotated view: dimensions swap for 90/270,
/// the origin corner is preserved, and callers clear `/Rotate` so the
/// viewer does not rotate the placement a second time. `None` for an
/// angle that is not a multiple of 90 (invalid per spec).
fn display_box_for_rotation(page_box: &[f64; 4], rotate: i64) -> Option<[f64; 4]> {
    let [x0, y0, x1, y1] = *page_box;
    match rotate.rem_euclid(360) {
        0 | 180 => Some(*page_box),
        90 | 270 => Some([x0, y0, x0 + (y1 - y0), y0 + (x1 - x0)]),
        _ => None,
    }
}

/// A page-box array object (integers when whole, reals otherwise).
fn box_array_object(page_box: &[f64; 4]) -> Object {
    Object::Array(
        page_box
            .iter()
            .map(|value| {
                if value.fract() == 0.0 && value.abs() < 9.0e15 {
                    Object::Integer(*value as i64)
                } else {
                    Object::Real(*value as f32)
                }
            })
            .collect(),
    )
}

/// Map a point from the page's unrotated user space into the display
/// space of a page rotated clockwise by `rotate` degrees (and then
/// un-rotated by clearing `/Rotate` against [`display_box_for_rotation`]).
///
/// With `u = (x - x0) / W`, `v = (y - y0) / H` in the unrotated box:
/// 90° maps `(u, v) -> (v, 1 - u)`, 180° `(u, v) -> (1 - u, 1 - v)`,
/// 270° `(u, v) -> (1 - v, u)`; scaled into the display box (which
/// preserves the origin corner and swaps dimensions for 90/270) this
/// is the anchored formulas in [`transformed_rect`]. `None` for an
/// angle that is not a multiple of 90.
fn transformed_rect(rect: &[f64; 4], page_box: &[f64; 4], rotate: i64) -> Option<[f64; 4]> {
    if !rect.iter().chain(page_box).all(|value| value.is_finite()) {
        return None;
    }
    if !matches!(rotate.rem_euclid(360), 0 | 90 | 180 | 270) {
        return None;
    }
    let [x0, y0, x1, y1] = *page_box;
    let map = |x: f64, y: f64| -> (f64, f64) {
        match rotate.rem_euclid(360) {
            90 => (x0 + (y - y0), y0 + (x1 - x)),
            180 => (x0 + (x1 - x), y0 + (y1 - y)),
            270 => (x0 + (y1 - y), y0 + (x - x0)),
            _ => (x, y),
        }
    };
    let (ax, ay) = map(rect[0], rect[1]);
    let (bx, by) = map(rect[2], rect[3]);
    Some([ax.min(bx), ay.min(by), ax.max(bx), ay.max(by)])
}

/// Remap every annotation `/Rect` on `page_id` from the unrotated
/// user space into the display space the redraw writes (N14), after
/// `/Rotate` is cleared and the box swapped. Handles `/Annots` as an
/// inline or indirect array and annotations as indirect objects
/// (dictionary or stream), inline dictionaries, or unparseable
/// entries (left as-is). Bounded by the cloned `/Annots` array
/// itself — one pass, no recursion into annotation contents.
fn remap_annotation_rects(
    doc: &mut lopdf::Document,
    page_id: lopdf::ObjectId,
    page_box: &[f64; 4],
    rotate: i64,
) {
    let Some(annots_obj) = doc
        .get_dictionary(page_id)
        .ok()
        .and_then(|dict| dict.get(b"Annots").cloned().ok())
    else {
        return;
    };
    let items: Vec<Object> = match &annots_obj {
        Object::Array(items) => items.clone(),
        Object::Reference(id) => match doc.get_object(*id) {
            Ok(Object::Array(items)) => items.clone(),
            _ => return,
        },
        _ => return,
    };
    let mut changed = false;
    let mut new_items: Vec<Object> = Vec::with_capacity(items.len());
    for item in &items {
        match item {
            Object::Reference(id) => {
                let rect_obj = match doc.get_object(*id).cloned() {
                    Ok(Object::Dictionary(dict)) => dict.get(b"Rect").cloned().ok(),
                    Ok(Object::Stream(stream)) => stream.dict.get(b"Rect").cloned().ok(),
                    _ => None,
                };
                let rect = rect_obj
                    .and_then(|obj| rect_from_object(doc, &obj))
                    .and_then(|rect| transformed_rect(&rect, page_box, rotate));
                if let Some(new_rect) = rect {
                    let mutated = match doc.get_object_mut(*id) {
                        Ok(Object::Dictionary(dict)) => {
                            dict.set("Rect", box_array_object(&new_rect));
                            true
                        }
                        Ok(Object::Stream(stream)) => {
                            stream.dict.set("Rect", box_array_object(&new_rect));
                            true
                        }
                        _ => false,
                    };
                    changed |= mutated;
                }
                new_items.push(item.clone());
            }
            Object::Dictionary(dict) => {
                let mut dict = dict.clone();
                let rect = dict
                    .get(b"Rect")
                    .ok()
                    .and_then(|obj| rect_from_object(doc, obj))
                    .and_then(|rect| transformed_rect(&rect, page_box, rotate));
                if let Some(new_rect) = rect {
                    dict.set("Rect", box_array_object(&new_rect));
                    changed = true;
                }
                new_items.push(Object::Dictionary(dict));
            }
            Object::Stream(stream) => {
                let mut stream = stream.clone();
                let rect = stream
                    .dict
                    .get(b"Rect")
                    .ok()
                    .and_then(|obj| rect_from_object(doc, obj))
                    .and_then(|rect| transformed_rect(&rect, page_box, rotate));
                if let Some(new_rect) = rect {
                    stream.dict.set("Rect", box_array_object(&new_rect));
                    changed = true;
                }
                new_items.push(Object::Stream(stream));
            }
            other => new_items.push(other.clone()),
        }
    }
    if changed {
        if let Ok(page) = doc.get_dictionary_mut(page_id) {
            page.set("Annots", Object::Array(new_items));
        }
    }
}

/// Re-encode a decoded image as PNG for tesseract (whose PNG support
/// is universal, unlike whatever format the endpoint returned).
fn encode_png(img: &image::DynamicImage) -> Result<Vec<u8>, String> {
    let mut png = Vec::new();
    img.write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
        .map_err(|e| format!("cannot encode returned image as PNG for OCR: {e}"))?;
    Ok(png)
}

/// Resolve the tesseract binary: an explicit non-default config value
/// wins; the plain `tesseract` sentinel falls back to a non-empty
/// `RAZORPDF_TESSERACT_PATH` value (the same resolution core's
/// `VlmConfig::default` uses for `ocr_binary`).
fn resolve_tesseract_binary(configured: &str, env_path: Option<&str>) -> String {
    if configured != "tesseract" {
        return configured.to_string();
    }
    match env_path {
        Some(value) if !value.trim().is_empty() => value.to_string(),
        _ => configured.to_string(),
    }
}

/// Run tesseract TSV OCR over `png` (the RETURNED image, in its own
/// pixel dimensions `img_w`×`img_h`); `Err(reason)` is a reportable
/// skip. The child runs under `timeout` and is killed on expiry (the
/// std-child equivalent of core's `kill_on_drop` runner — this crate
/// has no tokio dependency), and the spill file is created with
/// `create_new` under a unique pid+counter name so a planted symlink
/// in the temp dir cannot redirect the write.
fn ocr_page(
    png: &[u8],
    tesseract: &str,
    timeout: Duration,
    page_box: &[f64; 4],
    img_w: u32,
    img_h: u32,
) -> Result<Vec<OcrWord>, String> {
    use std::io::Write as _;
    // Bounded create_new attempts (inside the helper): each consumes
    // a fresh counter tag, so a planted file/symlink at a predicted
    // name fails closed and the next tag is tried instead of
    // following it.
    let (path, mut file) = match create_new_temp_file("ocr", ".png") {
        Ok(pair) => pair,
        Err(e) => return Err(format!("cannot spill page PNG for OCR: {e}")),
    };
    if let Err(e) = file.write_all(png) {
        let _ = std::fs::remove_file(&path);
        return Err(format!("cannot spill page PNG for OCR: {e}"));
    }
    drop(file);
    let result = run_tesseract(tesseract, &path, timeout, page_box, img_w, img_h);
    let _ = std::fs::remove_file(&path);
    result
}

/// Create a fresh temp file with `create_new`, trying a bounded
/// number of unique pid+counter names so a planted file/symlink at
/// a predicted name fails closed instead of being followed.
fn create_new_temp_file(stem: &str, extension: &str) -> std::io::Result<(PathBuf, std::fs::File)> {
    let mut last_error: Option<std::io::Error> = None;
    for _ in 0..16 {
        let tag = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "razorpdf-redraw-{stem}-{}-{tag}{extension}",
            std::process::id()
        ));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(file) => return Ok((path, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                last_error = Some(e);
            }
            Err(e) => return Err(e),
        }
    }
    Err(last_error.unwrap_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "unique temp name exhausted (16 create_new attempts)",
        )
    }))
}

/// Removes its temp files on drop, including on early returns.
struct TempFiles(Vec<PathBuf>);

impl Drop for TempFiles {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn file_exceeds(path: &Path, cap: u64) -> bool {
    std::fs::metadata(path).is_ok_and(|meta| meta.len() > cap)
}

/// Read at most `cap` bytes from `path` (regular-file reads never
/// block on a pipe reader the way joining a drain thread could).
fn read_capped(path: &Path, cap: u64) -> Result<Vec<u8>, String> {
    use std::io::Read as _;
    let mut buf = Vec::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(cap).read_to_end(&mut buf))
        .map_err(|e| format!("cannot read tesseract output: {e}"))?;
    Ok(buf)
}

/// Run tesseract with stdout/stderr redirected to `create_new`
/// temp files — NOT pipes. There are no pipe-drain threads to join,
/// so a wrapper binary whose grandchild inherits the output fd
/// cannot block the return on either the timeout path or the
/// success path (a joined drain thread would wait for the
/// grandchild to close the pipe). Output sizes are polled while
/// waiting so a spewing child is killed at its budget instead of
/// filling the temp filesystem.
fn run_tesseract(
    tesseract: &str,
    png_path: &Path,
    timeout: Duration,
    page_box: &[f64; 4],
    img_w: u32,
    img_h: u32,
) -> Result<Vec<OcrWord>, String> {
    let (stdout_path, stdout_file) = create_new_temp_file("ocr-stdout", ".txt")
        .map_err(|e| format!("cannot spill tesseract stdout for OCR: {e}"))?;
    let (stderr_path, stderr_file) = match create_new_temp_file("ocr-stderr", ".txt") {
        Ok(pair) => pair,
        Err(e) => {
            let _ = std::fs::remove_file(&stdout_path);
            return Err(format!("cannot spill tesseract stderr for OCR: {e}"));
        }
    };
    // Removed on drop, including every early return below. A
    // detached grandchild may still hold the unlinked file open;
    // its writes then go nowhere and cannot block us.
    let _cleanup = TempFiles(vec![stdout_path.clone(), stderr_path.clone()]);
    let mut child = match std::process::Command::new(tesseract)
        .arg(png_path)
        .arg("stdout")
        .arg("tsv")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::from(stdout_file))
        .stderr(std::process::Stdio::from(stderr_file))
        .spawn()
    {
        Ok(child) => child,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(format!(
                "tesseract not found on PATH (tried '{tesseract}'); \
                 page replaced with image only"
            ));
        }
        Err(e) => return Err(format!("tesseract failed to run: {e}")),
    };
    // Bounded wait mirroring core's pdftoppm runner: poll `try_wait`,
    // and on expiry kill + reap the child (the std equivalent of
    // core's `kill_on_drop`) so no hung tesseract is orphaned. Every
    // iteration either finishes, kills, or sleeps toward the deadline.
    // On timeout we return right after kill+wait: with temp-file
    // redirect there is nothing to join, so a grandchild still
    // holding the inherited fd cannot extend the return.
    let deadline = std::time::Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "tesseract timed out after {}s and was killed; \
                         page replaced with image only",
                        timeout.as_secs()
                    ));
                }
                if file_exceeds(&stdout_path, MAX_OCR_OUTPUT_BYTES as u64) {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("tesseract output exceeds size budget; OCR skipped".to_string());
                }
                if file_exceeds(&stderr_path, MAX_OCR_STDERR_BYTES) {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("tesseract stderr exceeds size budget; OCR skipped".to_string());
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("tesseract failed to run: {e}"));
            }
        }
    };
    // Regular-file reads: bounded by the checks below and never
    // blocked by a still-running grandchild holding the fd.
    let stderr = read_capped(&stderr_path, 4096)?;
    if !status.success() {
        let clipped: String = String::from_utf8_lossy(&stderr).chars().take(200).collect();
        return Err(format!("tesseract exited with {status}: {clipped}"));
    }
    if file_exceeds(&stdout_path, MAX_OCR_OUTPUT_BYTES as u64) {
        return Err("tesseract output exceeds size budget; OCR skipped".to_string());
    }
    if file_exceeds(&stderr_path, MAX_OCR_STDERR_BYTES) {
        return Err("tesseract stderr exceeds size budget; OCR skipped".to_string());
    }
    let stdout = read_capped(&stdout_path, MAX_OCR_OUTPUT_BYTES as u64)?;
    let text = String::from_utf8_lossy(&stdout);
    Ok(parse_tsv(&text, img_w, img_h, page_box))
}

/// Parse tesseract TSV (word level 5 only) into PDF-point words.
///
/// Pixel coordinates are in the OCR'd image's own pixel space
/// (`img_w`×`img_h`); they scale to points by the display box size
/// divided by the pixel size, independently per axis.
fn parse_tsv(tsv: &str, img_w: u32, img_h: u32, page_box: &[f64; 4]) -> Vec<OcrWord> {
    if img_w == 0 || img_h == 0 {
        return Vec::new();
    }
    let scale_x = (page_box[2] - page_box[0]) / f64::from(img_w);
    let scale_y = (page_box[3] - page_box[1]) / f64::from(img_h);
    let mut words = Vec::new();
    for line in tsv.lines() {
        if words.len() >= MAX_OCR_WORDS {
            break;
        }
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() < 12 || cols[0] != "5" {
            continue;
        }
        let conf: f64 = cols[10].trim().parse().unwrap_or(-1.0);
        if conf < 30.0 {
            continue;
        }
        let text = cols[11..].join(" ").trim().to_string();
        if text.is_empty() {
            continue;
        }
        let (Ok(left), Ok(top), Ok(width), Ok(height)) = (
            cols[6].trim().parse::<f64>(),
            cols[7].trim().parse::<f64>(),
            cols[8].trim().parse::<f64>(),
            cols[9].trim().parse::<f64>(),
        ) else {
            continue;
        };
        if !(width > 0.0 && height > 0.0) {
            continue;
        }
        let size = (height * scale_y * 0.9).max(1.0);
        words.push(OcrWord {
            x: page_box[0] + left * scale_x,
            baseline_y: page_box[3] - (top + height) * scale_y + size * 0.2,
            size,
            text,
        });
    }
    words
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write as IoWrite};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex, MutexGuard};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_path(tag: &str) -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "razorpdf-redraw-{tag}-{}-{n}.pdf",
            std::process::id()
        ))
    }

    fn write_pdf(tag: &str, bytes: &[u8]) -> PathBuf {
        let path = temp_path(tag);
        std::fs::write(&path, bytes).expect("write fixture");
        path
    }

    /// A real 2x2 PNG generated at runtime (no remembered constants).
    fn tiny_png_bytes() -> Vec<u8> {
        let img = image::RgbImage::from_pixel(2, 2, image::Rgb([200, 30, 30]));
        let mut png: Vec<u8> = Vec::new();
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
            .expect("encode tiny png");
        png
    }

    fn tiny_png_b64() -> String {
        base64::engine::general_purpose::STANDARD.encode(tiny_png_bytes())
    }

    /// A solid-colour PNG of the given size (the "returned" image a
    /// mock endpoint hands back; distinct dimensions/colour from any
    /// page render so tests can tell which image OCR consumed).
    fn solid_png_b64(w: u32, h: u32, rgb: [u8; 3]) -> String {
        let img = image::RgbImage::from_pixel(w, h, image::Rgb(rgb));
        let mut png: Vec<u8> = Vec::new();
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
            .expect("encode solid png");
        base64::engine::general_purpose::STANDARD.encode(png)
    }

    /// PNG CRC-32 (zlib polynomial), bitwise — test-only helper so the
    /// patched IHDR below carries a valid chunk CRC.
    fn png_crc32(data: &[u8]) -> u32 {
        let mut crc: u32 = 0xFFFF_FFFF;
        for &byte in data {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    (crc >> 1) ^ 0xEDB8_8320
                } else {
                    crc >> 1
                };
            }
        }
        crc ^ 0xFFFF_FFFF
    }

    /// A PNG whose IHDR claims 16000x16000 while the coded data stays
    /// tiny: only a header pre-check can reject this without decoding.
    fn oversized_png_b64() -> String {
        let mut png = tiny_png_bytes();
        assert_eq!(&png[12..16], b"IHDR", "fixture layout");
        png[16..20].copy_from_slice(&16_000u32.to_be_bytes());
        png[20..24].copy_from_slice(&16_000u32.to_be_bytes());
        let crc = png_crc32(&png[12..29]);
        png[29..33].copy_from_slice(&crc.to_be_bytes());
        base64::engine::general_purpose::STANDARD.encode(png)
    }

    #[derive(Clone, Copy)]
    enum Scenario {
        Happy,
        Http500,
        TextOnly,
        BadImage,
        OversizedHeader,
        /// Returns a 200x100 solid [10,200,30] image: distinct from any
        /// synthetic page render (1275x1650 white/grey at 150dpi).
        Returned200x100,
    }

    /// Test entry point: redraws whose rasterizer is the synthetic
    /// canvas, so the suite stays green on hosts without poppler.
    /// The public `redraw_page` (real raster only) is exercised by the
    /// D15 test through the failing-rasterizer path.
    async fn redraw_synthetic(
        input: &Path,
        out: &Path,
        page: usize,
        instruction: &str,
        config: &RedrawConfig,
    ) -> Result<RedrawReport, EditError> {
        redraw_page_inner(input, out, page, instruction, config, &|_pdf, page, dpi| {
            Some(razorpdf_core::vlm::cropper::render_synthetic_canvas(
                page, dpi,
            ))
        })
        .await
    }

    /// Write an executable fake `tesseract` script; returns its path.
    #[cfg(unix)]
    fn fake_tesseract(tag: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "razorpdf-redraw-fake-{tag}-{}-{n}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("fake dir");
        let path = dir.join("tesseract");
        std::fs::write(&path, body).expect("fake bin");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("fake chmod");
        path
    }

    /// A fake tesseract that copies its input PNG to `capture` and
    /// emits one confident TSV word: FINAL at left=20 top=10 w=40 h=10.
    #[cfg(unix)]
    fn capturing_final_fake(tag: &str, capture: &Path) -> PathBuf {
        let body = format!(
            "#!/bin/sh\ncp \"$1\" '{}'\n\
             printf 'level\\tpage_num\\tblock_num\\tpar_num\\tline_num\\tword_num\\tleft\\ttop\\twidth\\theight\\tconf\\ttext\\n'\n\
             printf '5\\t1\\t1\\t1\\t1\\t1\\t20\\t10\\t40\\t10\\t90\\tFINAL\\n'\n",
            capture.display()
        );
        fake_tesseract(tag, &body)
    }

    fn page_content_string(doc: &lopdf::Document, page_id: lopdf::ObjectId) -> String {
        String::from_utf8_lossy(&doc.get_page_content(page_id).expect("page content")).into_owned()
    }

    /// One-shot local mock endpoint: captures the request body, replies
    /// per scenario. No external network.
    fn spawn_mock(scenario: Scenario) -> (u16, Arc<Mutex<String>>, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock");
        let port = listener.local_addr().expect("addr").port();
        let captured = Arc::new(Mutex::new(String::new()));
        let captured_writer = Arc::clone(&captured);
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(15)))
                .expect("timeout");
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut content_len = 0usize;
            loop {
                let mut line = String::new();
                let n = reader.read_line(&mut line).expect("read header");
                if n == 0 || line == "\r\n" {
                    break;
                }
                if let Some(len) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    content_len = len.trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0u8; content_len];
            reader.read_exact(&mut body).expect("read body");
            if let Ok(mut guard) = captured_writer.lock() {
                *guard = String::from_utf8_lossy(&body).into_owned();
            }
            let (status, payload) = match scenario {
                Scenario::Happy => (
                    "200 OK",
                    format!(
                        "{{\"choices\":[{{\"message\":{{\"content\":\"![redrawn](data:image/png;base64,{})\"}}}}]}}",
                        tiny_png_b64()
                    ),
                ),
                Scenario::TextOnly => (
                    "200 OK",
                    "{\"choices\":[{\"message\":{\"content\":\"I cannot draw that.\"}}]}"
                        .to_string(),
                ),
                Scenario::BadImage => (
                    "200 OK",
                    "{\"choices\":[{\"message\":{\"content\":\"data:image/png;base64,AAAA\"}}]}"
                        .to_string(),
                ),
                Scenario::OversizedHeader => (
                    "200 OK",
                    format!(
                        "{{\"choices\":[{{\"message\":{{\"content\":\"![redrawn](data:image/png;base64,{})\"}}}}]}}",
                        oversized_png_b64()
                    ),
                ),
                Scenario::Returned200x100 => (
                    "200 OK",
                    format!(
                        "{{\"choices\":[{{\"message\":{{\"content\":\"![redrawn](data:image/png;base64,{})\"}}}}]}}",
                        solid_png_b64(200, 100, [10, 200, 30])
                    ),
                ),
                Scenario::Http500 => ("500 Internal Server Error", "boom".to_string()),
            };
            let response = format!(
                "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{payload}",
                payload.len()
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        });
        (port, captured, handle)
    }

    fn lock(captured: &Arc<Mutex<String>>) -> MutexGuard<'_, String> {
        captured.lock().expect("capture lock")
    }

    fn config_for(port: u16) -> RedrawConfig {
        RedrawConfig {
            vlm_url: Some(format!("http://127.0.0.1:{port}/chat/completions")),
            vlm_model: Some("mock-image-model".to_string()),
            image_response: true,
            timeout_secs: 10,
            ..RedrawConfig::default()
        }
    }

    #[tokio::test]
    async fn happy_path_replaces_page_and_reports_missing_tesseract() {
        let src = write_pdf(
            "happy-src",
            &razorpdf_core::test_fixtures::draft_status_pdf(),
        );
        let before = std::fs::read(&src).expect("read src");
        let (port, captured, server) = spawn_mock(Scenario::Happy);
        let mut config = config_for(port);
        config.tesseract_path = "/nonexistent/razorpdf-tesseract-missing".to_string();
        let out = temp_path("happy-out");
        let report = redraw_synthetic(&src, &out, 1, "make it blue", &config)
            .await
            .expect("redraw happy");
        server.join().expect("server thread");
        assert_eq!(report.page, 1);
        assert_eq!(report.ocr, "skipped", "{report:?}");
        assert!(
            report
                .ocr_detail
                .as_deref()
                .unwrap_or_default()
                .contains("not found"),
            "{report:?}"
        );
        assert_eq!((report.width_px, report.height_px), (2, 2));
        assert!(report.image_bytes > 0);
        // Request shape: instruction + PNG data URI + model on the wire.
        let body = lock(&captured).clone();
        assert!(body.contains("make it blue"), "request: {body}");
        assert!(body.contains("data:image/png;base64,"), "request prefix");
        assert!(body.contains("mock-image-model"), "request: {body}");
        // Output carries the image XObject; input untouched.
        let doc = lopdf::Document::load(&out).expect("load output");
        assert_eq!(doc.get_pages().len(), 1);
        let page_id = doc.get_pages()[&1u32];
        let resources = crate::page_resources(&doc, page_id);
        let xobj_obj = resources.get(b"XObject").expect("xobjects key");
        let xobjects = crate::resolve_dict(&doc, xobj_obj).expect("xobjects");
        let img = xobjects.get(b"RZPDRRedrawImg").expect("image xobject");
        let img_obj = match img {
            lopdf::Object::Reference(id) => doc.get_object(*id).expect("image object"),
            other => other,
        };
        let img_dict = match img_obj {
            lopdf::Object::Stream(stream) => &stream.dict,
            lopdf::Object::Dictionary(dict) => dict,
            other => panic!("image xobject is {other:?}"),
        };
        assert_eq!(
            img_dict.get(b"Subtype").and_then(Object::as_name).ok(),
            Some(b"Image".as_slice())
        );
        assert_eq!(std::fs::read(&src).expect("reread src"), before);
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[tokio::test]
    async fn http_500_names_status_and_writes_nothing() {
        let src = write_pdf(
            "err500-src",
            &razorpdf_core::test_fixtures::draft_status_pdf(),
        );
        let (port, _captured, server) = spawn_mock(Scenario::Http500);
        let out = temp_path("err500-out");
        let err = redraw_synthetic(&src, &out, 1, "make it blue", &config_for(port))
            .await
            .expect_err("500 must fail");
        server.join().expect("server thread");
        assert!(matches!(err, EditError::Redraw { .. }), "{err:?}");
        assert!(err.to_string().contains("500"), "{err}");
        assert!(!out.exists());
        let _ = std::fs::remove_file(&src);
    }

    #[tokio::test]
    async fn text_only_response_is_a_clear_no_image_error() {
        let src = write_pdf(
            "text-src",
            &razorpdf_core::test_fixtures::draft_status_pdf(),
        );
        let (port, _captured, server) = spawn_mock(Scenario::TextOnly);
        let out = temp_path("text-out");
        let err = redraw_synthetic(&src, &out, 1, "make it blue", &config_for(port))
            .await
            .expect_err("text-only must fail");
        server.join().expect("server thread");
        assert!(err.to_string().contains("no image"), "{err}");
        assert!(!out.exists());
        let _ = std::fs::remove_file(&src);
    }

    #[tokio::test]
    async fn undecodable_image_bytes_are_named() {
        let src = write_pdf(
            "badimg-src",
            &razorpdf_core::test_fixtures::draft_status_pdf(),
        );
        let (port, _captured, server) = spawn_mock(Scenario::BadImage);
        let out = temp_path("badimg-out");
        let err = redraw_synthetic(&src, &out, 1, "make it blue", &config_for(port))
            .await
            .expect_err("bad image must fail");
        server.join().expect("server thread");
        assert!(err.to_string().contains("decodable"), "{err}");
        assert!(!out.exists());
        let _ = std::fs::remove_file(&src);
    }

    #[tokio::test]
    async fn oversized_image_header_is_rejected_before_decode() {
        let src = write_pdf(
            "bigheader-src",
            &razorpdf_core::test_fixtures::draft_status_pdf(),
        );
        let (port, _captured, server) = spawn_mock(Scenario::OversizedHeader);
        let out = temp_path("bigheader-out");
        let err = redraw_synthetic(&src, &out, 1, "make it blue", &config_for(port))
            .await
            .expect_err("oversized header must fail");
        server.join().expect("server thread");
        assert!(matches!(err, EditError::Redraw { .. }), "{err:?}");
        let msg = err.to_string();
        assert!(
            msg.contains("unacceptable dimensions 16000x16000"),
            "header pre-check must name the claimed dimensions: {msg}"
        );
        assert!(!out.exists());
        let _ = std::fs::remove_file(&src);
    }

    #[tokio::test]
    async fn ocr_disabled_and_capability_gate() {
        let src = write_pdf(
            "gate-src",
            &razorpdf_core::test_fixtures::draft_status_pdf(),
        );
        let out = temp_path("gate-out");
        // Capability gate fires before any file/network work beyond load.
        let config = RedrawConfig {
            image_response: false,
            ..RedrawConfig::default()
        };
        let err = redraw_synthetic(&src, &out, 1, "make it blue", &config)
            .await
            .expect_err("capability gate");
        assert!(matches!(err, EditError::InvalidRedraw { .. }), "{err:?}");
        assert!(err.to_string().contains("image_response"), "{err}");

        let (port, _captured, server) = spawn_mock(Scenario::Happy);
        let mut config = config_for(port);
        config.ocr = false;
        let report = redraw_synthetic(&src, &out, 1, "make it blue", &config)
            .await
            .expect("redraw no-ocr");
        server.join().expect("server thread");
        assert_eq!(report.ocr, "disabled");
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[tokio::test]
    async fn bad_page_and_empty_instruction_are_named() {
        let src = write_pdf(
            "badargs-src",
            &razorpdf_core::test_fixtures::draft_status_pdf(),
        );
        let out = temp_path("badargs-out");
        let config = config_for(9);
        let err = redraw_synthetic(&src, &out, 9, "make it blue", &config)
            .await
            .expect_err("page out of range");
        assert!(err.to_string().contains('9'), "{err}");
        let err = redraw_synthetic(&src, &out, 1, "  ", &config)
            .await
            .expect_err("empty instruction");
        assert!(err.to_string().contains("instruction"), "{err}");
        let _ = std::fs::remove_file(&src);
    }

    #[test]
    fn parse_tsv_keeps_confident_words_in_points() {
        let tsv = "level\tpage_num\tblock_num\tpar_num\tline_num\tword_num\tleft\ttop\twidth\theight\tconf\ttext\n\
                   5\t1\t1\t1\t1\t1\t150\t300\t60\t20\t90\tHello\n\
                   5\t1\t1\t1\t1\t2\t220\t300\t60\t20\t10\tfaint\n\
                   4\t1\t1\t1\t1\t0\t0\t0\t612\t792\t-1\t\n";
        // Image is exactly page-sized (612x792 px): scale is 1pt/px.
        let words = parse_tsv(tsv, 612, 792, &[0.0, 0.0, 612.0, 792.0]);
        assert_eq!(words.len(), 1, "{words:?}");
        assert_eq!(words[0].text, "Hello");
        assert!((words[0].x - 150.0).abs() < 0.01, "{words:?}");
        assert!((words[0].size - 18.0).abs() < 0.01, "{words:?}");
        // Half-size image (306x396 px) over the same box: scale 2pt/px.
        let words = parse_tsv(tsv, 306, 396, &[0.0, 0.0, 612.0, 792.0]);
        assert_eq!(words.len(), 1, "{words:?}");
        assert!((words[0].x - 300.0).abs() < 0.01, "{words:?}");
        assert!((words[0].size - 36.0).abs() < 0.01, "{words:?}");
        // Zero-sized image yields no words rather than dividing by 0.
        assert!(parse_tsv(tsv, 0, 0, &[0.0, 0.0, 612.0, 792.0]).is_empty());
    }

    /// D15: with no real raster available, redraw must fail typed and
    /// write nothing — never fall back to the synthetic grey-bar canvas.
    #[tokio::test]
    async fn missing_real_raster_is_a_typed_error_and_writes_nothing() {
        let src = write_pdf(
            "noraster-src",
            &razorpdf_core::test_fixtures::draft_status_pdf(),
        );
        let out = temp_path("noraster-out");
        let config = config_for(9);
        let err = redraw_page_inner(
            &src,
            &out,
            1,
            "make it blue",
            &config,
            &|_pdf, _page, _dpi| None,
        )
        .await
        .expect_err("missing rasterizer must fail");
        assert!(matches!(err, EditError::Redraw { .. }), "{err:?}");
        let msg = err.to_string();
        assert!(msg.contains("pdftoppm"), "{msg}");
        assert!(msg.contains("real raster"), "{msg}");
        assert!(msg.contains("synthetic"), "{msg}");
        assert!(!out.exists(), "no output may be written");
        // Control: the fixture itself is valid and the synthetic canvas
        // the old code fell back to does render — so the failure above
        // is specifically the refused fallback, not a broken fixture.
        let bytes = std::fs::read(&src).expect("read src");
        let pages = razorpdf_core::extractor::extract_document(&bytes, "fixture").expect("extract");
        let canvas = razorpdf_core::vlm::cropper::render_synthetic_canvas(&pages[0], 150);
        assert!(canvas.width() > 0 && canvas.height() > 0);
        let _ = std::fs::remove_file(&src);
    }

    #[test]
    fn display_box_swaps_only_for_quarter_turns() {
        let portrait = [0.0, 0.0, 612.0, 792.0];
        assert_eq!(display_box_for_rotation(&portrait, 0), Some(portrait));
        assert_eq!(display_box_for_rotation(&portrait, 180), Some(portrait));
        assert_eq!(display_box_for_rotation(&portrait, 360), Some(portrait));
        assert_eq!(
            display_box_for_rotation(&portrait, 90),
            Some([0.0, 0.0, 792.0, 612.0])
        );
        assert_eq!(
            display_box_for_rotation(&portrait, 270),
            Some([0.0, 0.0, 792.0, 612.0])
        );
        assert_eq!(
            display_box_for_rotation(&portrait, -90),
            Some([0.0, 0.0, 792.0, 612.0])
        );
        assert_eq!(display_box_for_rotation(&portrait, 45), None);
        // Origin is preserved for non-zero page-box origins.
        assert_eq!(
            display_box_for_rotation(&[10.0, 20.0, 622.0, 812.0], 90),
            Some([10.0, 20.0, 802.0, 632.0])
        );
    }

    /// N14 (unit): `transformed_rect` maps a rect into display space
    /// for every quarter turn, preserves a non-zero box origin, and
    /// rejects non-quarter turns and non-finite input.
    #[test]
    fn transformed_rect_maps_quarter_turns() {
        let page = [0.0, 0.0, 612.0, 792.0];
        let rect = [72.0, 700.0, 200.0, 720.0];
        assert_eq!(transformed_rect(&rect, &page, 0), Some(rect));
        assert_eq!(
            transformed_rect(&rect, &page, 90),
            Some([700.0, 412.0, 720.0, 540.0])
        );
        assert_eq!(
            transformed_rect(&rect, &page, 180),
            Some([412.0, 72.0, 540.0, 92.0])
        );
        assert_eq!(
            transformed_rect(&rect, &page, 270),
            Some([72.0, 72.0, 92.0, 200.0])
        );
        assert_eq!(
            transformed_rect(&rect, &page, -90),
            transformed_rect(&rect, &page, 270)
        );
        assert_eq!(transformed_rect(&rect, &page, 45), None);
        assert_eq!(
            transformed_rect(&[0.0, f64::INFINITY, 1.0, 2.0], &page, 90),
            None
        );
        // Non-zero origin: 90° maps (x, y) -> (10 + (y - 20), 20 + (622 - x)).
        assert_eq!(
            transformed_rect(
                &[82.0, 720.0, 210.0, 740.0],
                &[10.0, 20.0, 622.0, 812.0],
                90
            ),
            Some([710.0, 432.0, 730.0, 560.0])
        );
    }

    fn rotated90_pdf() -> Vec<u8> {
        let mut doc = lopdf::Document::load_mem(&razorpdf_core::test_fixtures::draft_status_pdf())
            .expect("load fixture");
        let page_id = doc.get_pages()[&1u32];
        doc.get_dictionary_mut(page_id)
            .expect("page dict")
            .set("Rotate", Object::Integer(90));
        let mut buf = Vec::new();
        doc.save_to(&mut buf).expect("serialize fixture");
        buf
    }

    /// D17: a 90°-rotated page comes out with Rotate cleared, the box
    /// swapped, and an upright placement cm (no double rotation).
    #[tokio::test]
    async fn rotated_page_clears_rotate_and_swaps_box() {
        let src = write_pdf("rot90-src", &rotated90_pdf());
        let (port, _captured, server) = spawn_mock(Scenario::Happy);
        let mut config = config_for(port);
        config.ocr = false;
        let out = temp_path("rot90-out");
        let report = redraw_synthetic(&src, &out, 1, "make it blue", &config)
            .await
            .expect("redraw rotated");
        server.join().expect("server thread");
        assert_eq!(report.page, 1);
        let doc = lopdf::Document::load(&out).expect("load output");
        let page_id = doc.get_pages()[&1u32];
        let dict = doc.get_dictionary(page_id).expect("page dict");
        assert_eq!(
            dict.get(b"Rotate").and_then(Object::as_i64).unwrap_or(-1),
            0,
            "Rotate must be cleared so the viewer does not re-rotate"
        );
        let media = crate::rect_from_object(&doc, dict.get(b"MediaBox").expect("mediabox"))
            .expect("mediabox numbers");
        assert_eq!(media, [0.0, 0.0, 792.0, 612.0]);
        let content = page_content_string(&doc, page_id);
        assert!(
            content.contains("792 0 0 612 0 0 cm"),
            "upright placement into swapped box, got: {content}"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    /// D16: OCR must consume the RETURNED image (200x100 solid green),
    /// not the original render, and word coordinates must scale by
    /// the returned size against the 612x792pt box.
    #[cfg(unix)]
    #[tokio::test]
    async fn ocr_runs_on_returned_image_scaled_by_its_pixels() {
        let src = write_pdf(
            "ocrret-src",
            &razorpdf_core::test_fixtures::draft_status_pdf(),
        );
        let capture = temp_path("ocr-capture");
        let _ = std::fs::remove_file(&capture);
        let bin = capturing_final_fake("final", &capture);
        let (port, _captured, server) = spawn_mock(Scenario::Returned200x100);
        let mut config = config_for(port);
        config.tesseract_path = bin.to_string_lossy().into_owned();
        let out = temp_path("ocrret-out");
        let report = redraw_synthetic(&src, &out, 1, "make it FINAL", &config)
            .await
            .expect("redraw with OCR");
        server.join().expect("server thread");
        assert_eq!(report.ocr, "applied", "{report:?}");
        assert_eq!((report.width_px, report.height_px), (200, 100));
        // The fake copied exactly what it was handed: it must be the
        // returned 200x100 [10,200,30] image, not the 1275x1650
        // synthetic render of the original page.
        let captured = std::fs::read(&capture).expect("fake must have captured its input");
        let decoded = image::load_from_memory(&captured).expect("captured png decodes");
        assert_eq!((decoded.width(), decoded.height()), (200, 100));
        assert_eq!(decoded.to_rgb8().get_pixel(0, 0).0, [10, 200, 30]);
        // FINAL at 20,10 in a 200x100 image over 612x792pt:
        // x = 20*612/200 = 61.2; size = 10*792/100*0.9 = 71.28;
        // baseline = 792 - 20*7.92 + 71.28*0.2 = 647.856.
        let doc = lopdf::Document::load(&out).expect("load output");
        let page_id = doc.get_pages()[&1u32];
        let content = page_content_string(&doc, page_id);
        assert!(content.contains("(FINAL)"), "{content}");
        assert!(content.contains("61.2 647.856"), "{content}");
        assert!(content.contains("71.28 Tf"), "{content}");
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
        let _ = std::fs::remove_file(&capture);
        let _ = std::fs::remove_dir_all(bin.parent().expect("parent"));
    }

    /// D32 (unit): explicit config wins; the `tesseract` sentinel
    /// falls back to a non-empty env value.
    #[test]
    fn resolve_tesseract_binary_env_precedence() {
        assert_eq!(
            resolve_tesseract_binary("/opt/tess", Some("/env/tess")),
            "/opt/tess"
        );
        assert_eq!(
            resolve_tesseract_binary("tesseract", Some("/env/tess")),
            "/env/tess"
        );
        assert_eq!(
            resolve_tesseract_binary("tesseract", Some("  ")),
            "tesseract"
        );
        assert_eq!(resolve_tesseract_binary("tesseract", None), "tesseract");
    }

    /// D32: with config at the plain sentinel, a fake binary named by
    /// RAZORPDF_TESSERACT_PATH is the one invoked.
    #[cfg(unix)]
    #[tokio::test]
    async fn env_tesseract_path_binary_is_invoked() {
        let src = write_pdf(
            "ocrenv-src",
            &razorpdf_core::test_fixtures::draft_status_pdf(),
        );
        let capture = temp_path("ocr-env-capture");
        let _ = std::fs::remove_file(&capture);
        let bin = capturing_final_fake("env", &capture);
        let (port, _captured, server) = spawn_mock(Scenario::Happy);
        let mut config = config_for(port);
        config.tesseract_path = "tesseract".to_string();
        std::env::set_var("RAZORPDF_TESSERACT_PATH", &bin);
        let out = temp_path("ocrenv-out");
        let result = redraw_synthetic(&src, &out, 1, "make it blue", &config).await;
        std::env::remove_var("RAZORPDF_TESSERACT_PATH");
        let report = result.expect("redraw via env tesseract");
        server.join().expect("server thread");
        assert_eq!(report.ocr, "applied", "{report:?}");
        assert!(capture.exists(), "env-named fake must have been invoked");
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
        let _ = std::fs::remove_file(&capture);
        let _ = std::fs::remove_dir_all(bin.parent().expect("parent"));
    }

    /// D21: a sleeping tesseract is timed out and killed — proven by
    /// the exec-form fake's recorded pid disappearing from /proc.
    #[cfg(unix)]
    #[test]
    fn tesseract_timeout_kills_child() {
        let pidfile = std::env::temp_dir().join(format!(
            "razorpdf-redraw-fake-slowkill-{}-child.pid",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&pidfile);
        let body = format!(
            "#!/bin/sh\necho $$ > '{}'\nexec sleep 5\n",
            pidfile.display()
        );
        let bin = fake_tesseract("slowkill", &body);
        let started = std::time::Instant::now();
        let err = ocr_page(
            &tiny_png_bytes(),
            &bin.to_string_lossy(),
            Duration::from_secs(1),
            &[0.0, 0.0, 612.0, 792.0],
            2,
            2,
        )
        .expect_err("sleeping tesseract must time out");
        let elapsed = started.elapsed();
        assert!(err.contains("timed out"), "{err}");
        assert!(
            elapsed < Duration::from_secs(4),
            "timeout must fire well before the 5s sleep ends, took {elapsed:?}"
        );
        assert!(pidfile.exists(), "fake must have recorded its pid");
        let pid_text = std::fs::read_to_string(&pidfile).expect("read pidfile");
        let pid: u32 = pid_text.trim().parse().expect("pidfile holds a pid");
        let proc_dir = PathBuf::from(format!("/proc/{pid}"));
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let mut child_gone = !proc_dir.exists();
        while !child_gone && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(25));
            child_gone = !proc_dir.exists();
        }
        if !child_gone {
            let _ = std::process::Command::new("kill")
                .arg("-9")
                .arg(pid.to_string())
                .status();
        }
        let _ = std::fs::remove_dir_all(bin.parent().expect("parent"));
        let _ = std::fs::remove_file(&pidfile);
        assert!(
            child_gone,
            "tesseract child pid {pid} must be dead after timeout"
        );
    }

    /// D21 (round 2): a wrapper tesseract whose NON-exec grandchild
    /// inherits stdout/stderr must not hang the timeout return. The
    /// direct child (`sh` running `sleep 6 & wait`) is killed at the
    /// 1s budget, but the grandchild keeps the inherited output fd
    /// open for ~6s; joining a pipe-drain thread would block until
    /// it exits (reviewer probe: 6.02s). The call must return in
    /// <3s with the timed-out error.
    #[cfg(unix)]
    #[test]
    fn tesseract_timeout_returns_despite_grandchild_holding_output() {
        let bin = fake_tesseract("grandchild-timeout", "#!/bin/sh\nsleep 6 &\nwait\n");
        let started = std::time::Instant::now();
        let err = ocr_page(
            &tiny_png_bytes(),
            &bin.to_string_lossy(),
            Duration::from_secs(1),
            &[0.0, 0.0, 612.0, 792.0],
            2,
            2,
        )
        .expect_err("grandchild-backed tesseract must time out");
        let elapsed = started.elapsed();
        let _ = std::fs::remove_dir_all(bin.parent().expect("parent"));
        assert!(err.contains("timed out"), "{err}");
        assert!(
            elapsed < Duration::from_secs(3),
            "timeout return must not wait for the grandchild's 6s sleep, took {elapsed:?}"
        );
    }

    /// D21 (round 2): the success path has the same hazard — the
    /// fake emits a confident TSV word, backgrounds a 6s grandchild
    /// that inherits stdout/stderr, and exits. Joining pipe drains
    /// would wait out the sleep; the call must return the word in
    /// <3s.
    #[cfg(unix)]
    #[test]
    fn tesseract_success_returns_despite_grandchild_holding_output() {
        let body = "#!/bin/sh\nprintf '5\\t1\\t1\\t1\\t1\\t1\\t20\\t10\\t40\\t10\\t90\\tFINAL\\n'\nsleep 6 &\n";
        let bin = fake_tesseract("grandchild-success", body);
        let started = std::time::Instant::now();
        let words = ocr_page(
            &tiny_png_bytes(),
            &bin.to_string_lossy(),
            Duration::from_secs(1),
            &[0.0, 0.0, 612.0, 792.0],
            2,
            2,
        )
        .expect("ocr must succeed despite background grandchild");
        let elapsed = started.elapsed();
        let _ = std::fs::remove_dir_all(bin.parent().expect("parent"));
        assert_eq!(words.len(), 1, "{words:?}");
        assert_eq!(words[0].text, "FINAL");
        assert!(
            elapsed < Duration::from_secs(3),
            "success return must not wait for the grandchild's 6s sleep, took {elapsed:?}"
        );
    }

    /// D21: the OCR spill file is created with create_new — planted
    /// symlinks at predicted names are not followed (victim intact).
    #[cfg(unix)]
    #[test]
    fn ocr_spill_refuses_planted_symlinks() {
        let victim = temp_path("spill-victim");
        std::fs::write(&victim, b"sentinel").expect("victim");
        let base = TEMP_COUNTER.load(Ordering::Relaxed);
        let pid = std::process::id();
        let mut planted: Vec<PathBuf> = Vec::new();
        for tag in base..base + 8 {
            let link = std::env::temp_dir().join(format!("razorpdf-redraw-ocr-{pid}-{tag}.png"));
            let _ = std::fs::remove_file(&link);
            if std::os::unix::fs::symlink(&victim, &link).is_ok() {
                planted.push(link);
            }
        }
        let bin = fake_tesseract("empty", "#!/bin/sh\nexit 0\n");
        let result = ocr_page(
            &tiny_png_bytes(),
            &bin.to_string_lossy(),
            Duration::from_secs(5),
            &[0.0, 0.0, 612.0, 792.0],
            2,
            2,
        );
        for link in &planted {
            let _ = std::fs::remove_file(link);
        }
        let words = result.expect("ocr over planted names must retry past them");
        assert!(words.is_empty(), "{words:?}");
        assert_eq!(
            std::fs::read(&victim).expect("victim intact"),
            b"sentinel",
            "create_new must refuse to follow the planted symlink"
        );
        let _ = std::fs::remove_file(&victim);
        let _ = std::fs::remove_dir_all(bin.parent().expect("parent"));
    }

    /// N12 fixture: the fixture page plus pre-existing `/Resources`
    /// entries a redraw must not keep — an old image and a Form
    /// XObject carrying old text, and an old font.
    fn pdf_with_old_resources() -> Vec<u8> {
        let mut doc = lopdf::Document::load_mem(&razorpdf_core::test_fixtures::draft_status_pdf())
            .expect("load fixture");
        let page_id = doc.get_pages()[&1u32];
        let old_font_id = doc.add_object(Object::Dictionary({
            let mut d = Dictionary::new();
            d.set("Type", Object::Name(b"Font".to_vec()));
            d.set("Subtype", Object::Name(b"Type1".to_vec()));
            d.set("BaseFont", Object::Name(b"Times-Roman".to_vec()));
            d
        }));
        let mut old_form_dict = Dictionary::new();
        old_form_dict.set("Type", Object::Name(b"XObject".to_vec()));
        old_form_dict.set("Subtype", Object::Name(b"Form".to_vec()));
        old_form_dict.set(
            "BBox",
            Object::Array(vec![
                Object::Integer(0),
                Object::Integer(0),
                Object::Integer(100),
                Object::Integer(100),
            ]),
        );
        let old_form_id =
            crate::add_stream_object(&mut doc, old_form_dict, b"BT (OLDLEAKTEXT) Tj ET".to_vec());
        let mut old_img_dict = Dictionary::new();
        old_img_dict.set("Type", Object::Name(b"XObject".to_vec()));
        old_img_dict.set("Subtype", Object::Name(b"Image".to_vec()));
        old_img_dict.set("Width", Object::Integer(1));
        old_img_dict.set("Height", Object::Integer(1));
        old_img_dict.set("ColorSpace", Object::Name(b"DeviceGray".to_vec()));
        old_img_dict.set("BitsPerComponent", Object::Integer(8));
        let old_img_id = crate::add_stream_object(&mut doc, old_img_dict, vec![128]);
        let mut xobjects = Dictionary::new();
        xobjects.set(b"OldImg", Object::Reference(old_img_id));
        xobjects.set(b"OldForm", Object::Reference(old_form_id));
        let mut fonts = Dictionary::new();
        fonts.set(b"OldFont", Object::Reference(old_font_id));
        let mut resources = Dictionary::new();
        resources.set("XObject", Object::Dictionary(xobjects));
        resources.set("Font", Object::Dictionary(fonts));
        doc.get_dictionary_mut(page_id)
            .expect("page dict")
            .set("Resources", Object::Dictionary(resources));
        let mut buf = Vec::new();
        doc.save_to(&mut buf).expect("serialize fixture");
        buf
    }

    /// N12: redraw replaces the page's `/Resources` wholesale — the
    /// old image, Form XObject (with the old text inside it) and font
    /// must not survive in the output, only the new image (and OCR
    /// font, when words are drawn) may be listed.
    #[tokio::test]
    async fn redraw_replaces_page_resources() {
        let src_bytes = pdf_with_old_resources();
        // Control: the fixture really carries the old resources, so
        // their absence below is the redraw's doing, not a vacuous
        // fixture.
        let fixture = lopdf::Document::load_mem(&src_bytes).expect("load fixture");
        let fixture_page = fixture.get_pages()[&1u32];
        let fixture_res = crate::page_resources(&fixture, fixture_page);
        let fixture_xobj = crate::resolve_dict(
            &fixture,
            fixture_res.get(b"XObject").expect("fixture xobjects"),
        )
        .expect("fixture xobject dict");
        assert!(
            fixture_xobj.get(b"OldImg").is_ok() && fixture_xobj.get(b"OldForm").is_ok(),
            "fixture must carry old image + form: {fixture_xobj:?}"
        );
        assert!(
            src_bytes
                .windows(b"OLDLEAKTEXT".len())
                .any(|w| w == b"OLDLEAKTEXT"),
            "fixture form content must carry the old text marker"
        );

        let src = write_pdf("n12-src", &src_bytes);
        let (port, _captured, server) = spawn_mock(Scenario::Happy);
        let mut config = config_for(port);
        config.ocr = false;
        let out = temp_path("n12-out");
        redraw_synthetic(&src, &out, 1, "make it blue", &config)
            .await
            .expect("redraw");
        server.join().expect("server thread");

        let doc = lopdf::Document::load(&out).expect("load output");
        let page_id = doc.get_pages()[&1u32];
        let resources = crate::page_resources(&doc, page_id);
        let xobjects =
            crate::resolve_dict(&doc, resources.get(b"XObject").expect("output xobjects"))
                .expect("output xobject dict");
        assert!(
            xobjects.get(b"RZPDRRedrawImg").is_ok(),
            "new image must be listed: {xobjects:?}"
        );
        assert!(
            xobjects.get(b"OldImg").is_err(),
            "old image must not survive redraw: {xobjects:?}"
        );
        assert!(
            xobjects.get(b"OldForm").is_err(),
            "old Form XObject must not survive redraw: {xobjects:?}"
        );
        assert_eq!(
            xobjects.len(),
            1,
            "only the redrawn image may remain: {xobjects:?}"
        );
        assert!(
            resources.get(b"Font").is_err(),
            "no OCR words drawn, so no font may remain: {resources:?}"
        );
        let out_bytes = std::fs::read(&out).expect("read output");
        assert!(
            !out_bytes
                .windows(b"OLDLEAKTEXT".len())
                .any(|w| w == b"OLDLEAKTEXT"),
            "old form text must not be recoverable from the output bytes"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    /// N14 fixture: a 90°-rotated page with a link annotation whose
    /// `/Rect` sits near the top-left of the *unrotated* page.
    fn rotated90_with_link_pdf() -> Vec<u8> {
        let mut doc = lopdf::Document::load_mem(&razorpdf_core::test_fixtures::draft_status_pdf())
            .expect("load fixture");
        let page_id = doc.get_pages()[&1u32];
        let mut link = Dictionary::new();
        link.set("Type", Object::Name(b"Annot".to_vec()));
        link.set("Subtype", Object::Name(b"Link".to_vec()));
        link.set(
            "Rect",
            Object::Array(vec![
                Object::Integer(72),
                Object::Integer(700),
                Object::Integer(200),
                Object::Integer(720),
            ]),
        );
        let link_id = doc.add_object(Object::Dictionary(link));
        let page = doc.get_dictionary_mut(page_id).expect("page dict");
        page.set("Rotate", Object::Integer(90));
        page.set("Annots", Object::Array(vec![Object::Reference(link_id)]));
        let mut buf = Vec::new();
        doc.save_to(&mut buf).expect("serialize fixture");
        buf
    }

    fn annot_rect(doc: &lopdf::Document, page_id: lopdf::ObjectId) -> [f64; 4] {
        let page = doc.get_dictionary(page_id).expect("page dict");
        let annots = page.get(b"Annots").expect("annots");
        let items = match annots {
            Object::Array(items) => items.clone(),
            Object::Reference(id) => match doc.get_object(*id).expect("annots array") {
                Object::Array(items) => items.clone(),
                other => panic!("annots is {other:?}"),
            },
            other => panic!("annots is {other:?}"),
        };
        let first = &items[0];
        let dict = crate::resolve_dict(doc, first).expect("annot dict");
        crate::rect_from_object(doc, dict.get(b"Rect").expect("rect")).expect("annot rect numbers")
    }

    /// N14: clearing `/Rotate` bakes the rotation into the page, so
    /// annotation rectangles must move into the new (display)
    /// coordinates — for this 90° page, `(x, y) -> (y, 612 - x)` on
    /// the 612x792 box, i.e. `[72 700 200 720] -> [700 412 720 540]`.
    #[tokio::test]
    async fn redraw_rotated_page_remaps_annotation_rects() {
        let src_bytes = rotated90_with_link_pdf();
        let fixture = lopdf::Document::load_mem(&src_bytes).expect("load fixture");
        assert_eq!(
            annot_rect(&fixture, fixture.get_pages()[&1u32]),
            [72.0, 700.0, 200.0, 720.0],
            "fixture annot rect (control)"
        );

        let src = write_pdf("n14-src", &src_bytes);
        let (port, _captured, server) = spawn_mock(Scenario::Happy);
        let mut config = config_for(port);
        config.ocr = false;
        let out = temp_path("n14-out");
        redraw_synthetic(&src, &out, 1, "make it blue", &config)
            .await
            .expect("redraw rotated");
        server.join().expect("server thread");

        let doc = lopdf::Document::load(&out).expect("load output");
        let page_id = doc.get_pages()[&1u32];
        let page = doc.get_dictionary(page_id).expect("page dict");
        assert_eq!(
            page.get(b"Rotate").and_then(Object::as_i64).unwrap_or(-1),
            0,
            "Rotate must be cleared (existing D17 behaviour)"
        );
        assert_eq!(
            annot_rect(&doc, page_id),
            [700.0, 412.0, 720.0, 540.0],
            "annot rect must be remapped into display coordinates"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }
}
