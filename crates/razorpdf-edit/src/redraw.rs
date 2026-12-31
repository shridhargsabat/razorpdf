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

use std::collections::HashSet;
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
/// has the rotation applied; annotation `/Rect`s and `/QuadPoints` are
/// remapped into the new display coordinates to match), with the page's
/// `/Resources` replaced by only the new image (and OCR font, when words
/// are drawn) so the old page's images/forms/fonts do not survive, the
/// old page's `/Thumb` and `/PieceInfo` dropped, structure-tree entries
/// tied to the redrawn page detached (their `/ActualText` and
/// marked-content references describe the replaced content), and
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

    // 0.4.8 N8: run the structure detach (visit budget + element
    // depth check) BEFORE rasterizing and calling the endpoint, so a
    // document that cannot be detached cleanly fails typed without
    // paying for a request that was certain to fail. The detach only
    // mutates this in-memory copy; nothing is written unless the
    // whole redraw succeeds and saves below.
    detach_structure_for_page(&mut doc, page_id).map_err(|reason| EditError::Redraw {
        path: input.to_path_buf(),
        reason,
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
        // display box, so annotation rectangles (and quad points) must
        // move into the new coordinate space too (N14, N17) or
        // links/widgets land in the wrong place (or off-page) in the
        // redrawn file.
        remap_annotation_geometry(&mut doc, page_id, &page_box, rotate);
    }
    if let Ok(dict) = doc.get_dictionary_mut(page_id) {
        dict.set("Contents", Object::Reference(content_id));
        dict.set("Resources", Object::Dictionary(resources));
        // N17: `/Thumb` is a raster of the OLD page and `/PieceInfo`
        // describes it — keeping either leaves old-page pixels/data
        // reachable from the redrawn page (the prune below then drops
        // the orphaned thumb stream). P3: the page `/Metadata` stream
        // likewise describes the OLD content, so it goes too.
        let _ = dict.remove(b"Thumb");
        let _ = dict.remove(b"PieceInfo");
        let _ = dict.remove(b"Metadata");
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
    // Structure entries tied to the redrawn page were already
    // detached before the endpoint call (0.4.8 N8, see above), so
    // their old texts are unreachable here and drop out in the prune.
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
    numbers_array_object(page_box)
}

/// A numbers-array object (integers when whole, reals otherwise).
fn numbers_array_object(values: &[f64]) -> Object {
    Object::Array(
        values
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

/// Read a numbers-array object (resolved, including indirect elements)
/// as floats. `None` for any non-array or non-numeric entry.
fn numbers_from_object(doc: &lopdf::Document, obj: &Object) -> Option<Vec<f64>> {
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
    let mut out = Vec::with_capacity(array.len());
    for item in array {
        let value = match item {
            Object::Reference(id) => doc.get_object(*id).ok()?,
            other => other,
        };
        out.push(f64::from(value.as_float().ok()?));
    }
    Some(out)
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
    let (ax, ay) = map_point(rect[0], rect[1], page_box, rotate);
    let (bx, by) = map_point(rect[2], rect[3], page_box, rotate);
    Some([ax.min(bx), ay.min(by), ax.max(bx), ay.max(by)])
}

/// Map one point into display space (see [`transformed_rect`]).
/// Callers validate `rotate` is a quarter turn first.
fn map_point(x: f64, y: f64, page_box: &[f64; 4], rotate: i64) -> (f64, f64) {
    let [x0, y0, x1, y1] = *page_box;
    match rotate.rem_euclid(360) {
        90 => (x0 + (y - y0), y0 + (x1 - x)),
        180 => (x0 + (x1 - x), y0 + (y1 - y)),
        270 => (x0 + (y1 - y), y0 + (x - x0)),
        _ => (x, y),
    }
}

/// Map annotation `/QuadPoints` (groups of 8 numbers: the TL, UR, BL,
/// LR corners of each quad, in that order) into display space (N17).
/// Each corner is mapped with the [`map_point`] rotation and the
/// group is re-ordered so the result again reads TL, UR, BL, LR in
/// the new space (a 90° turn sends the old TL corner to the TR
/// position, and so on). `None` for a length that is not a positive
/// multiple of 8, non-finite input, or a non-quarter turn.
fn transformed_quad_points(values: &[f64], page_box: &[f64; 4], rotate: i64) -> Option<Vec<f64>> {
    if values.is_empty()
        || !values.len().is_multiple_of(8)
        || !values.iter().chain(page_box).all(|value| value.is_finite())
        || !matches!(rotate.rem_euclid(360), 0 | 90 | 180 | 270)
    {
        return None;
    }
    // New TL/UR/BL/LR <- old corner indices, per quarter turn.
    let order: [usize; 4] = match rotate.rem_euclid(360) {
        90 => [2, 0, 3, 1],
        180 => [3, 2, 1, 0],
        270 => [1, 3, 0, 2],
        _ => [0, 1, 2, 3],
    };
    let mut out = Vec::with_capacity(values.len());
    for quad in values.as_chunks::<8>().0 {
        let corners: Vec<(f64, f64)> = (0..4)
            .map(|i| map_point(quad[2 * i], quad[2 * i + 1], page_box, rotate))
            .collect();
        for &source in &order {
            out.push(corners[source].0);
            out.push(corners[source].1);
        }
    }
    Some(out)
}

/// Map a flat `[x1 y1 x2 y2 ...]` point list into display space with
/// the same [`map_point`] rotation as `/Rect` (P3: `/Vertices` and
/// `/L`). `None` for an empty or odd-length list, non-finite input,
/// or a non-quarter turn (the entry is then left as-is).
fn transformed_point_list(values: &[f64], page_box: &[f64; 4], rotate: i64) -> Option<Vec<f64>> {
    if values.is_empty()
        || !values.len().is_multiple_of(2)
        || !values.iter().chain(page_box).all(|value| value.is_finite())
        || !matches!(rotate.rem_euclid(360), 0 | 90 | 180 | 270)
    {
        return None;
    }
    let mut out = Vec::with_capacity(values.len());
    for pair in values.as_chunks::<2>().0 {
        let (x, y) = map_point(pair[0], pair[1], page_box, rotate);
        out.push(x);
        out.push(y);
    }
    Some(out)
}

/// Permute annotation `/RD` inner margins for a clockwise page
/// rotation (0.4.9 N12; value order corrected in 0.4.10 fix D for
/// opus-review §4 N13). `/RD` is `[left top right bottom]` — the
/// distances from the annotation `/Rect` edges to the inner
/// rectangle — per ISO 32000-2 Table 180 (ISO 32000-1 Table 194
/// agrees). Note Ghostscript diverges and reads it as
/// `[left bottom right top]`; the pre-0.4.10 code followed that
/// order, which swaps the 90° and 270° results relative to the
/// standard (180° is unaffected: both orders are opposite pairs).
/// Unlike a point, the values themselves do not move with the
/// page box; they are reassigned to the edges their length now
/// borders. A clockwise quarter turn sends old bottom->left,
/// right->bottom, top->right and left->top, giving `[b l t r]`
/// (90°), `[r b l t]` (180°) or `[t r b l]` (270°) in the ISO
/// output order `[left top right bottom]` — the same rotation
/// [`transformed_rect`] and [`transformed_quad_points`] apply.
/// `None` for a length other than four, non-finite input, or a
/// non-quarter turn (the entry is then left as-is).
fn transformed_rd(values: &[f64], rotate: i64) -> Option<Vec<f64>> {
    if values.len() != 4
        || !values.iter().all(|value| value.is_finite())
        || !matches!(rotate.rem_euclid(360), 0 | 90 | 180 | 270)
    {
        return None;
    }
    let [left, top, right, bottom] = <[f64; 4]>::try_from(values).ok()?;
    Some(match rotate.rem_euclid(360) {
        90 => vec![bottom, left, top, right],
        180 => vec![right, bottom, left, top],
        270 => vec![top, right, bottom, left],
        _ => values.to_vec(),
    })
}

/// Map an annotation `/InkList` into display space (P3). The spec
/// shape is an array of strokes, each stroke a flat point list; a
/// flat numeric array is also accepted. Each point rotates with the
/// same [`map_point`] map as `/Rect`. `None` when any stroke does
/// not parse as an even finite point list (left as-is).
fn transformed_ink_list(
    doc: &lopdf::Document,
    obj: &Object,
    page_box: &[f64; 4],
    rotate: i64,
) -> Option<Object> {
    let items = match obj {
        Object::Array(items) => items.clone(),
        Object::Reference(id) => match doc.get_object(*id) {
            Ok(Object::Array(items)) => items.clone(),
            _ => return None,
        },
        _ => return None,
    };
    if items.is_empty() {
        return None;
    }
    let is_stroke_array = |item: &Object| match item {
        Object::Array(_) => true,
        Object::Reference(id) => matches!(doc.get_object(*id), Ok(Object::Array(_))),
        _ => false,
    };
    if items.iter().any(is_stroke_array) {
        let mut strokes = Vec::with_capacity(items.len());
        for item in &items {
            let values = numbers_from_object(doc, item)?;
            let mapped = transformed_point_list(&values, page_box, rotate)?;
            strokes.push(numbers_array_object(&mapped));
        }
        return Some(Object::Array(strokes));
    }
    let values = numbers_from_object(doc, obj)?;
    transformed_point_list(&values, page_box, rotate).map(|values| numbers_array_object(&values))
}

/// Remapped annotation geometry for one dictionary: each entry is
/// `Some` only when the source entry parses and transforms.
#[derive(Default)]
struct RemappedAnnotationGeometry {
    rect: Option<Object>,
    quad_points: Option<Object>,
    ink_list: Option<Object>,
    vertices: Option<Object>,
    line: Option<Object>,
    callout_line: Option<Object>,
    rd: Option<Object>,
}

impl RemappedAnnotationGeometry {
    fn is_empty(&self) -> bool {
        self.rect.is_none()
            && self.quad_points.is_none()
            && self.ink_list.is_none()
            && self.vertices.is_none()
            && self.line.is_none()
            && self.callout_line.is_none()
            && self.rd.is_none()
    }

    fn apply(&self, dict: &mut Dictionary) {
        if let Some(rect) = &self.rect {
            dict.set("Rect", rect.clone());
        }
        if let Some(quad_points) = &self.quad_points {
            dict.set("QuadPoints", quad_points.clone());
        }
        if let Some(ink_list) = &self.ink_list {
            dict.set("InkList", ink_list.clone());
        }
        if let Some(vertices) = &self.vertices {
            dict.set("Vertices", vertices.clone());
        }
        if let Some(line) = &self.line {
            dict.set("L", line.clone());
        }
        if let Some(callout_line) = &self.callout_line {
            dict.set("CL", callout_line.clone());
        }
        if let Some(rd) = &self.rd {
            dict.set("RD", rd.clone());
        }
    }
}

/// Remapped `/Rect`, `/QuadPoints`, `/InkList`, `/Vertices`, `/L`
/// and `/RD` objects for one annotation dictionary (N14 `/Rect`,
/// N17 `/QuadPoints`, P3 point lists, 0.4.9 N12 `/RD` margins): each
/// is `Some` only when the source entry parses and transforms. Any
/// may be present without the others.
fn remapped_annotation_geometry(
    doc: &lopdf::Document,
    dict: &Dictionary,
    page_box: &[f64; 4],
    rotate: i64,
) -> RemappedAnnotationGeometry {
    let rect = dict
        .get(b"Rect")
        .ok()
        .and_then(|obj| rect_from_object(doc, obj))
        .and_then(|rect| transformed_rect(&rect, page_box, rotate))
        .map(|rect| box_array_object(&rect));
    let quad_points = dict
        .get(b"QuadPoints")
        .ok()
        .and_then(|obj| numbers_from_object(doc, obj))
        .and_then(|values| transformed_quad_points(&values, page_box, rotate))
        .map(|values| numbers_array_object(&values));
    let ink_list = dict
        .get(b"InkList")
        .ok()
        .and_then(|obj| transformed_ink_list(doc, obj, page_box, rotate));
    let point_list = |key: &[u8]| {
        dict.get(key)
            .ok()
            .and_then(|obj| numbers_from_object(doc, obj))
            .and_then(|values| transformed_point_list(&values, page_box, rotate))
            .map(|values| numbers_array_object(&values))
    };
    RemappedAnnotationGeometry {
        rect,
        quad_points,
        ink_list,
        vertices: point_list(b"Vertices"),
        line: point_list(b"L"),
        // FreeText `/CL` is a two-point callout line: same point map.
        callout_line: point_list(b"CL"),
        // FreeText/Square/Circle `/RD` inner margins permute with
        // the rotation (0.4.9 N12) -- the distances stay, their
        // edges rotate.
        rd: dict
            .get(b"RD")
            .ok()
            .and_then(|obj| numbers_from_object(doc, obj))
            .and_then(|values| transformed_rd(&values, rotate))
            .map(|values| numbers_array_object(&values)),
    }
}

/// Remap every annotation `/Rect` and `/QuadPoints` on `page_id` from
/// the unrotated user space into the display space the redraw writes
/// (N14 rects, N17 quad points), after `/Rotate` is cleared and the
/// box swapped. Handles `/Annots` as an inline or indirect array and
/// annotations as indirect objects (dictionary or stream), inline
/// dictionaries, or unparseable entries (left as-is). Bounded by the
/// cloned `/Annots` array itself — one pass, no recursion into
/// annotation contents.
fn remap_annotation_geometry(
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
                let annot_dict = match doc.get_object(*id).cloned() {
                    Ok(Object::Dictionary(dict)) => Some(dict),
                    Ok(Object::Stream(stream)) => Some(stream.dict),
                    _ => None,
                };
                let remapped = annot_dict
                    .as_ref()
                    .map(|dict| remapped_annotation_geometry(doc, dict, page_box, rotate))
                    .unwrap_or_default();
                if !remapped.is_empty() {
                    let mutated = match doc.get_object_mut(*id) {
                        Ok(Object::Dictionary(dict)) => {
                            remapped.apply(dict);
                            true
                        }
                        Ok(Object::Stream(stream)) => {
                            remapped.apply(&mut stream.dict);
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
                let remapped = remapped_annotation_geometry(doc, &dict, page_box, rotate);
                if !remapped.is_empty() {
                    remapped.apply(&mut dict);
                    changed = true;
                }
                new_items.push(Object::Dictionary(dict));
            }
            Object::Stream(stream) => {
                let mut stream = stream.clone();
                let remapped = remapped_annotation_geometry(doc, &stream.dict, page_box, rotate);
                if !remapped.is_empty() {
                    remapped.apply(&mut stream.dict);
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

/// Budget of indirect structure objects visited while detaching
/// (N17). Exhausting it (or the depth cap) is an error: a partial
/// detach must never pass silently and leave old-page text behind
/// (N6).
const MAX_STRUCTURE_NODES: usize = 10_000;
/// Depth cap for the same walk, counting STRUCTURE ELEMENT nesting
/// only (one unit per element; 0.4.8 N8 -- `/K` and array hops no
/// longer consume it, so the cap trips at 64 elements as its message
/// says, not at ~22). Entries nested deeper error out (N6).
const MAX_STRUCTURE_DEPTH: usize = 64;
/// Stack-safety hop cap for the same walk: total recursion steps
/// (elements, `/K` links, array items, indirect hops) along one
/// path. Generous versus the element cap -- legit files nest arrays
/// a handful of hops per element -- and bounds the stack a crafted
/// indirect-array chain can force (charged budget alone would still
/// allow ~10k frames).
const MAX_STRUCTURE_HOPS: usize = 512;

/// What page(s) a detached subtree's surviving content belongs to,
/// accumulated bottom-up so an ancestor can tell whether its WHOLE
/// subtree is the redrawn page (0.4.8 N10).
#[derive(Clone, Copy, PartialEq, Eq)]
enum SubtreeContent {
    /// No content leaves (empty element, OBJR-style entry).
    Empty,
    /// At least one leaf, and every leaf was redrawn-page content.
    RedrawnOnly,
    /// At least one surviving leaf belongs to another context.
    HasOther,
}

impl SubtreeContent {
    fn combine(self, other: Self) -> Self {
        match (self, other) {
            (Self::HasOther, _) | (_, Self::HasOther) => Self::HasOther,
            (Self::RedrawnOnly, _) | (_, Self::RedrawnOnly) => Self::RedrawnOnly,
            _ => Self::Empty,
        }
    }
}

/// Whether `dict`'s `/Pg` entry references `page_id`.
fn dict_pg_is(dict: &Dictionary, page_id: lopdf::ObjectId) -> bool {
    dict.get(b"Pg").and_then(Object::as_reference).ok() == Some(page_id)
}

/// Effective tie to the redrawn page: an entry with its own `/Pg`
/// is tied only when that `/Pg` is the redrawn page; an entry with
/// no `/Pg` inherits the tie from its enclosing element
/// (`on_page`). An element naming another page stays untied even
/// under a tied parent.
fn dict_pg_tied(dict: &Dictionary, page_id: lopdf::ObjectId, on_page: bool) -> bool {
    if dict.get(b"Pg").is_ok() {
        dict_pg_is(dict, page_id)
    } else {
        on_page
    }
}

/// Remove the four structure text keys (`/ActualText`, `/Alt`, `/E`,
/// `/T`) from `dict` (0.4.9 N11): every detach branch that strips
/// old-page text removes all four, never `/ActualText` alone.
fn strip_text_keys(dict: &mut Dictionary) {
    for key in [b"ActualText".as_slice(), b"Alt", b"E", b"T"] {
        let _ = dict.remove(key);
    }
}

/// Whether `dict` is a marked-content reference (MCR): `/Type /MCR`,
/// or an `/MCID`-bearing dictionary with no kids of its own. (The
/// PDF key is `/MCID`; `/McID` was a typo that missed untyped MCRs.)
fn dict_is_mcr(dict: &Dictionary) -> bool {
    matches!(dict.get(b"Type"), Ok(Object::Name(name)) if name == b"MCR")
        || (dict.get(b"MCID").is_ok() && dict.get(b"K").is_err())
}

/// Whether one `/K` entry is a direct MCR child naming `page_id`
/// (N6): a direct or indirect MCR dictionary whose own `/Pg` is the
/// page, possibly nested inside `/K` arrays, but never inside a
/// child structure element (that element's own tie decides its
/// subtree). Indirect arrays are visited once (`seen`) and the scan
/// is depth-capped, so cyclic/shared arrays terminate.
fn k_entry_is_direct_mcr_for_page(
    doc: &lopdf::Document,
    entry: &Object,
    page_id: lopdf::ObjectId,
    seen: &mut HashSet<lopdf::ObjectId>,
    depth: usize,
) -> bool {
    if depth > MAX_STRUCTURE_DEPTH {
        return false;
    }
    match entry {
        Object::Dictionary(dict) => dict_is_mcr(dict) && dict_pg_is(dict, page_id),
        Object::Array(items) => items
            .iter()
            .any(|item| k_entry_is_direct_mcr_for_page(doc, item, page_id, seen, depth + 1)),
        Object::Reference(id) => {
            if !seen.insert(*id) {
                return false;
            }
            if let Some(dict) = crate::resolve_dict(doc, entry) {
                return dict_is_mcr(&dict) && dict_pg_is(&dict, page_id);
            }
            match doc.get_object(*id) {
                Ok(Object::Array(items)) => {
                    let items = items.clone();
                    items.iter().any(|item| {
                        k_entry_is_direct_mcr_for_page(doc, item, page_id, seen, depth + 1)
                    })
                }
                _ => false,
            }
        }
        _ => false,
    }
}

/// Whether any DIRECT MCR child of `dict` names the redrawn page
/// (N6): an element with no `/Pg` (or a `/Pg` for another page) can
/// still be tied to the page purely through an MCR in its `/K`.
fn dict_has_direct_mcr_for_page(
    doc: &lopdf::Document,
    dict: &Dictionary,
    page_id: lopdf::ObjectId,
) -> bool {
    dict.get(b"K")
        .is_ok_and(|k| k_entry_is_direct_mcr_for_page(doc, k, page_id, &mut HashSet::new(), 0))
}

/// Whether `dict` is a structure element: `/Type /StructElem`, or any
/// dictionary carrying `/K` (elements are the only `/K` bearers the
/// detach walk recurses into; the tree root is handled separately).
fn dict_is_struct_elem(dict: &Dictionary) -> bool {
    matches!(dict.get(b"Type"), Ok(Object::Name(name)) if name == b"StructElem")
        || dict.get(b"K").is_ok()
}

/// Replace the dictionary of indirect object `id` with `dict`
/// (dictionary or stream object).
fn set_object_dict(doc: &mut lopdf::Document, id: lopdf::ObjectId, dict: Dictionary) {
    match doc.get_object_mut(id) {
        Ok(Object::Dictionary(target)) => *target = dict,
        Ok(Object::Stream(stream)) => stream.dict = dict,
        _ => {}
    }
}

/// Detach one structure element dictionary, returning the rewritten
/// dictionary and what its subtree's content belongs to
/// ([`SubtreeContent`], for the N10 ancestor rule). Two distinct
/// ties (0.4.8 N7):
/// - the `/Pg`-based tie (`pg_tied`: own `/Pg` naming the page, or
///   no `/Pg` under a `/Pg`-tied enclosing element) is passed to the
///   `/K` walk as `on_page`, so bare MCIDs and inherited MCRs for
///   the redrawn page drop out -- and only it drops children;
/// - the MCR-based tie (a direct MCR child naming the page, N6)
///   never drops children by itself; it only joins `pg_tied` in
///   stripping this element's text keys.
///
/// Text keys (`/ActualText`, `/Alt`, `/E`, `/T`) strip when the
/// element is tied by either route OR when its whole subtree is
/// redrawn-page content (0.4.8 N10; 0.4.9 N11 shape A: even when the
/// element's own `/Pg` names another page, the subtree decides);
/// `/Pg` strips only on the `/Pg`-based tie, so an element naming
/// another page keeps it.
/// `elem_depth` counts structure-element nesting only (0.4.8 N8).
/// Budget/depth exhaustion sets `budget_exceeded` (charged on
/// attempt) so the caller can error instead of stopping silently.
#[allow(clippy::too_many_arguments)]
fn detach_struct_elem_dict(
    doc: &mut lopdf::Document,
    dict: &Dictionary,
    page_id: lopdf::ObjectId,
    on_page: bool,
    visited: &mut HashSet<lopdf::ObjectId>,
    budget: &mut usize,
    budget_exceeded: &mut bool,
    elem_depth: usize,
    hops: usize,
) -> (Dictionary, SubtreeContent) {
    let pg_tied = dict_pg_tied(dict, page_id, on_page);
    let mcr_tied = dict_has_direct_mcr_for_page(doc, dict, page_id);
    let mut dict = dict.clone();
    let has_k = dict.get(b"K").is_ok();
    let k_outcome = dict.get(b"K").ok().and_then(|k| {
        detach_k_entry(
            doc,
            k,
            pg_tied,
            page_id,
            visited,
            budget,
            budget_exceeded,
            elem_depth,
            hops + 1,
        )
    });
    let (new_k, k_content) = match k_outcome {
        Some((obj, content)) => (Some(obj), content),
        // A dropped /K means its (only) content was redrawn-page
        // content; no /K at all is neutral.
        None if has_k => (None, SubtreeContent::RedrawnOnly),
        None => (None, SubtreeContent::Empty),
    };
    // This element's own contribution: a `/Pg` tie says its content
    // lives on that page even when `/K` is empty or mixed. An
    // element naming ANOTHER page contributes "other" only when its
    // subtree is not wholly redrawn-page content (0.4.9 N11 shape
    // A): when the whole `/K` subtree is redrawn-page content, the
    // subtree -- not the ancestor's own `/Pg` -- decides, so the
    // ancestor strips like any redrawn-only element (its `/Pg`
    // itself still strips only on the `/Pg`-based tie below).
    let own = if pg_tied {
        SubtreeContent::RedrawnOnly
    } else if dict.get(b"Pg").is_ok() && k_content != SubtreeContent::RedrawnOnly {
        SubtreeContent::HasOther
    } else {
        SubtreeContent::Empty
    };
    let content = own.combine(k_content);
    if pg_tied || mcr_tied || content == SubtreeContent::RedrawnOnly {
        strip_text_keys(&mut dict);
    }
    if pg_tied {
        let _ = dict.remove(b"Pg");
    }
    match new_k {
        Some(k) => dict.set("K", k),
        None => {
            let _ = dict.remove(b"K");
        }
    }
    (dict, content)
}

/// Rewrite one `/K` entry for the redrawn page (N17), returning
/// `None` when the entry describes the replaced content and must be
/// dropped by its parent array, else the rewritten entry plus what
/// its subtree's content belongs to ([`SubtreeContent`]):
/// - a bare integer MCID under a `/Pg`-tied element (`on_page` is
///   the `/Pg`-based tie only, 0.4.8 N7 -- an MCR-based tie on the
///   parent never reaches here);
/// - a marked-content reference (direct or indirect) tied to the
///   page (its own `/Pg`, or inherited from the enclosing element).
///   Structure-element children are always kept (recursed into and
///   detached in place) so the tree shape survives; indirect objects
///   are visited once (`visited`) and the walk is capped by `budget`
///   decremented on attempt, so cyclic or huge trees terminate.
///   `elem_depth` counts structure-element nesting only (0.4.8 N8:
///   one unit per element); `hops` bounds total recursion steps for
///   stack safety. Exhausting either (or the budget) sets
///   `budget_exceeded` instead of silently leaving the rest attached
///   (N6).
#[allow(clippy::too_many_arguments)]
fn detach_k_entry(
    doc: &mut lopdf::Document,
    entry: &Object,
    on_page: bool,
    page_id: lopdf::ObjectId,
    visited: &mut HashSet<lopdf::ObjectId>,
    budget: &mut usize,
    budget_exceeded: &mut bool,
    elem_depth: usize,
    hops: usize,
) -> Option<(Object, SubtreeContent)> {
    if hops > MAX_STRUCTURE_HOPS {
        *budget_exceeded = true;
        return Some((entry.clone(), SubtreeContent::Empty));
    }
    match entry {
        Object::Integer(_) => {
            if on_page {
                None
            } else {
                Some((entry.clone(), SubtreeContent::HasOther))
            }
        }
        Object::Array(items) => {
            let mut kept: Vec<Object> = Vec::with_capacity(items.len());
            let mut content = SubtreeContent::Empty;
            for item in items {
                match detach_k_entry(
                    doc,
                    item,
                    on_page,
                    page_id,
                    visited,
                    budget,
                    budget_exceeded,
                    elem_depth,
                    hops + 1,
                ) {
                    Some((obj, item_content)) => {
                        content = content.combine(item_content);
                        kept.push(obj);
                    }
                    None => content = content.combine(SubtreeContent::RedrawnOnly),
                }
            }
            if kept.is_empty() {
                None
            } else {
                Some((Object::Array(kept), content))
            }
        }
        Object::Dictionary(dict) => {
            let pg_tied = dict_pg_tied(dict, page_id, on_page);
            if dict_is_mcr(dict) {
                if pg_tied {
                    return None;
                }
                return Some((entry.clone(), SubtreeContent::HasOther));
            }
            if dict_is_struct_elem(dict) {
                if elem_depth + 1 > MAX_STRUCTURE_DEPTH {
                    *budget_exceeded = true;
                    return Some((entry.clone(), SubtreeContent::Empty));
                }
                let (dict, content) = detach_struct_elem_dict(
                    doc,
                    dict,
                    page_id,
                    on_page,
                    visited,
                    budget,
                    budget_exceeded,
                    elem_depth + 1,
                    hops + 1,
                );
                return Some((Object::Dictionary(dict), content));
            }
            // Other direct dictionaries (e.g. OBJR): an annotation
            // reference to the redrawn page keeps its place (the
            // annotation itself is remapped, not removed), but its
            // `/ActualText` described the old content — drop it.
            // 0.4.9 N11 shape B: a tied untyped dict (neither
            // `/Type` nor `/K`) loses all four text keys, not only
            // `/ActualText`.
            if pg_tied {
                let mut dict = dict.clone();
                strip_text_keys(&mut dict);
                return Some((Object::Dictionary(dict), SubtreeContent::Empty));
            }
            Some((entry.clone(), SubtreeContent::Empty))
        }
        Object::Reference(id) => {
            if !visited.insert(*id) {
                return Some((entry.clone(), SubtreeContent::Empty));
            }
            if *budget == 0 {
                *budget_exceeded = true;
                return Some((entry.clone(), SubtreeContent::Empty));
            }
            *budget -= 1;
            let Some(dict) = crate::resolve_dict(doc, entry) else {
                // An indirect `/K` array: walk its items like an
                // inline array (an MCR child here is still a direct
                // child) and store the kept items back.
                let items = match doc.get_object(*id) {
                    Ok(Object::Array(items)) => items.clone(),
                    _ => return Some((entry.clone(), SubtreeContent::Empty)),
                };
                let mut kept: Vec<Object> = Vec::with_capacity(items.len());
                let mut content = SubtreeContent::Empty;
                for item in &items {
                    match detach_k_entry(
                        doc,
                        item,
                        on_page,
                        page_id,
                        visited,
                        budget,
                        budget_exceeded,
                        elem_depth,
                        hops + 1,
                    ) {
                        Some((obj, item_content)) => {
                            content = content.combine(item_content);
                            kept.push(obj);
                        }
                        None => content = content.combine(SubtreeContent::RedrawnOnly),
                    }
                }
                if kept.is_empty() {
                    return None;
                }
                if let Ok(Object::Array(target)) = doc.get_object_mut(*id) {
                    *target = kept;
                }
                return Some((entry.clone(), content));
            };
            if dict_is_struct_elem(&dict) {
                if elem_depth + 1 > MAX_STRUCTURE_DEPTH {
                    *budget_exceeded = true;
                    return Some((entry.clone(), SubtreeContent::Empty));
                }
                let (dict, content) = detach_struct_elem_dict(
                    doc,
                    &dict,
                    page_id,
                    on_page,
                    visited,
                    budget,
                    budget_exceeded,
                    elem_depth + 1,
                    hops + 1,
                );
                set_object_dict(doc, *id, dict);
                return Some((entry.clone(), content));
            }
            let pg_tied = dict_pg_tied(&dict, page_id, on_page);
            if dict_is_mcr(&dict) {
                if pg_tied {
                    return None;
                }
                return Some((entry.clone(), SubtreeContent::HasOther));
            }
            // 0.4.9 N11 shape B (indirect twin of the direct-dict
            // branch): a tied untyped object loses all four text
            // keys, even when `/ActualText` itself is absent.
            if pg_tied {
                let mut dict = dict;
                strip_text_keys(&mut dict);
                set_object_dict(doc, *id, dict);
            }
            Some((entry.clone(), SubtreeContent::Empty))
        }
        other => Some((other.clone(), SubtreeContent::Empty)),
    }
}

/// Result of scrubbing one number-tree node: the rewritten
/// dictionary, whether anything changed, and the key range still
/// present in the node's subtree (`None` when empty or when the
/// walk bailed on budget/depth -- the caller errors then).
struct NumberTreeScrub {
    dict: Dictionary,
    changed: bool,
    range: Option<(i64, i64)>,
}

/// Scrub one number-tree node (N7): drop the `/Nums` pair whose key
/// is `key` — the redrawn page's `/StructParents` — and recurse
/// into `/Kids` children (direct or indirect). Only that key is
/// removed: a pair for another page that happens to reference a
/// detached element keeps its structure mapping. Indirect kids are
/// mutated in place; each indirect node is visited once (`visited`),
/// so cyclic trees terminate. The walk is depth-capped
/// ([`MAX_STRUCTURE_DEPTH`] `/Kids` levels) and charges the shared
/// structure `budget` per node (0.4.8 N9 -- an unbounded `/Kids`
/// chain previously recursed until the stack overflowed and aborted
/// the process); exhaustion sets `budget_exceeded`. When anything
/// changed, a present `/Limits` is recomputed from the keys that
/// remain (and removed when none do) (0.4.8 P3).
#[allow(clippy::too_many_arguments)]
fn scrub_number_tree_dict(
    doc: &mut lopdf::Document,
    dict: &Dictionary,
    key: i64,
    visited: &mut HashSet<lopdf::ObjectId>,
    budget: &mut usize,
    budget_exceeded: &mut bool,
    depth: usize,
) -> NumberTreeScrub {
    if depth > MAX_STRUCTURE_DEPTH || *budget == 0 {
        *budget_exceeded = true;
        return NumberTreeScrub {
            dict: dict.clone(),
            changed: false,
            range: None,
        };
    }
    *budget -= 1;
    let mut out = dict.clone();
    let mut changed = false;
    let mut range: Option<(i64, i64)> = None;
    let mut extend_range = |candidate: Option<(i64, i64)>| {
        if let Some((lo, hi)) = candidate {
            range = Some(match range {
                Some((cur_lo, cur_hi)) => (cur_lo.min(lo), cur_hi.max(hi)),
                None => (lo, hi),
            });
        }
    };
    if let Ok(nums_obj) = dict.get(b"Nums") {
        if let Some(nums) = numbers_items(doc, nums_obj) {
            let mut kept: Vec<Object> = Vec::with_capacity(nums.len());
            for pair in nums.chunks(2) {
                // 0.4.9 N11 shape C: a ParentTree key stored as an
                // indirect integer resolves before comparison (and
                // contributes to the surviving-key range when kept).
                let pair_key = if pair.len() == 2 {
                    match &pair[0] {
                        Object::Reference(id) => doc
                            .get_object(*id)
                            .ok()
                            .and_then(|resolved| resolved.as_i64().ok()),
                        other => other.as_i64().ok(),
                    }
                } else {
                    None
                };
                if pair_key != Some(key) {
                    if let Some(k) = pair_key {
                        extend_range(Some((k, k)));
                    }
                    kept.extend(pair.iter().cloned());
                }
            }
            if kept.len() != nums.len() {
                out.set("Nums", Object::Array(kept));
                changed = true;
            }
        }
    }
    if let Ok(kids_obj) = dict.get(b"Kids") {
        if let Some(kids) = numbers_items(doc, kids_obj) {
            let mut new_kids: Vec<Object> = Vec::with_capacity(kids.len());
            let mut kids_changed = false;
            for kid in &kids {
                match kid {
                    Object::Reference(id) => {
                        if visited.insert(*id) {
                            if let Some(kid_dict) = crate::resolve_dict(doc, kid) {
                                let scrubbed = scrub_number_tree_dict(
                                    doc,
                                    &kid_dict,
                                    key,
                                    visited,
                                    budget,
                                    budget_exceeded,
                                    depth + 1,
                                );
                                extend_range(scrubbed.range);
                                if scrubbed.changed {
                                    set_object_dict(doc, *id, scrubbed.dict);
                                    kids_changed = true;
                                }
                            }
                        }
                        new_kids.push(kid.clone());
                    }
                    Object::Dictionary(kid_dict) => {
                        let scrubbed = scrub_number_tree_dict(
                            doc,
                            kid_dict,
                            key,
                            visited,
                            budget,
                            budget_exceeded,
                            depth + 1,
                        );
                        extend_range(scrubbed.range);
                        kids_changed |= scrubbed.changed;
                        new_kids.push(Object::Dictionary(scrubbed.dict));
                    }
                    other => new_kids.push(other.clone()),
                }
            }
            if kids_changed {
                out.set("Kids", Object::Array(new_kids));
                changed = true;
            }
        }
    }
    // `/Limits` must describe the keys that remain after a removal
    // (0.4.8 P3); only touch it when this subtree changed, and only
    // when the node carries one (never invent one for flat trees).
    if changed && dict.get(b"Limits").is_ok() {
        match range {
            Some((lo, hi)) => {
                out.set(
                    "Limits",
                    Object::Array(vec![Object::Integer(lo), Object::Integer(hi)]),
                );
            }
            None => {
                let _ = out.remove(b"Limits");
            }
        }
    }
    NumberTreeScrub {
        dict: out,
        changed,
        range,
    }
}

/// Scrub the `/ParentTree` number tree (N7): remove only the pair
/// keyed by the redrawn page's `/StructParents` (`struct_parents`),
/// in both flat `/Nums` and `/Kids`-shaped trees. A page without
/// `/StructParents` has no ParentTree key to remove. Returns the
/// rewritten dictionary when `parent_tree` is an inline dictionary
/// the caller owns; indirect trees are mutated in place and return
/// `None`. Charges the shared structure `budget` (0.4.8 N9);
/// exhaustion sets `budget_exceeded` for the caller to error on.
fn scrub_parent_tree(
    doc: &mut lopdf::Document,
    parent_tree: &Object,
    struct_parents: Option<i64>,
    budget: &mut usize,
    budget_exceeded: &mut bool,
) -> Option<Dictionary> {
    let key = struct_parents?;
    let mut visited: HashSet<lopdf::ObjectId> = HashSet::new();
    match parent_tree {
        Object::Reference(id) => {
            visited.insert(*id);
            let dict = crate::resolve_dict(doc, parent_tree)?;
            let scrubbed =
                scrub_number_tree_dict(doc, &dict, key, &mut visited, budget, budget_exceeded, 0);
            if scrubbed.changed {
                set_object_dict(doc, *id, scrubbed.dict);
            }
            None
        }
        Object::Dictionary(dict) => {
            let scrubbed =
                scrub_number_tree_dict(doc, dict, key, &mut visited, budget, budget_exceeded, 0);
            if scrubbed.changed {
                Some(scrubbed.dict)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Resolve a `/Nums`-style array object (direct or indirect).
fn numbers_items(doc: &lopdf::Document, obj: &Object) -> Option<Vec<Object>> {
    match obj {
        Object::Array(items) => Some(items.clone()),
        Object::Reference(id) => match doc.get_object(*id) {
            Ok(Object::Array(items)) => Some(items.clone()),
            _ => None,
        },
        _ => None,
    }
}

/// N17/N6/N7 (+0.4.8 N7/N8/N9/N10): detach structure-tree entries
/// pointing at the redrawn page's replaced content. Walking the
/// tree from `/StructTreeRoot`, every element tied to the redrawn
/// page (its own `/Pg` is the page, it has no `/Pg` under a
/// `/Pg`-tied enclosing element, or a direct MCR child names the
/// page) loses the text keys `/ActualText`, `/Alt`, `/E`, `/T`
/// (plus `/Pg` on the `/Pg`-based tie only) and drops its
/// marked-content `/K` entries (bare MCIDs and MCRs for that page,
/// dropped on the `/Pg`-based tie only); elements whose WHOLE
/// subtree is redrawn-page content also lose the text keys (N10);
/// MCRs naming the page anywhere in the tree drop out of their
/// parent `/K`; and from the `/ParentTree` only the pair keyed by
/// the page's `/StructParents` is removed (other pages' keys
/// survive, `/Kids` trees included, depth-capped and budget-shared
/// per N9). Untied elements (and the tree shape itself) are
/// preserved. Everything dropped here becomes unreachable and is
/// removed by the caller's prune. Budget/depth exhaustion is `Err`
/// (N6): the caller writes no output rather than a partial detach.
/// Runs BEFORE the endpoint call (0.4.8 N8).
fn detach_structure_for_page(
    doc: &mut lopdf::Document,
    page_id: lopdf::ObjectId,
) -> Result<(), String> {
    let catalog_id = doc.trailer.get(b"Root").and_then(Object::as_reference).ok();
    let Some(catalog_id) = catalog_id else {
        return Ok(());
    };
    let root_obj = match doc.get_object(catalog_id) {
        Ok(Object::Dictionary(catalog)) => catalog.get(b"StructTreeRoot").cloned().ok(),
        _ => None,
    };
    let Some(root_obj) = root_obj else {
        return Ok(());
    };
    // N7: the only ParentTree key a redraw may remove is this page's.
    // 0.4.8 P3: `/StructParents` may be an indirect integer object.
    let struct_parents_obj = doc
        .get_dictionary(page_id)
        .ok()
        .and_then(|page| page.get(b"StructParents").cloned().ok());
    let struct_parents = struct_parents_obj.and_then(|obj| match &obj {
        Object::Reference(id) => doc
            .get_object(*id)
            .ok()
            .and_then(|resolved| resolved.as_i64().ok()),
        _ => obj.as_i64().ok(),
    });
    let mut visited: HashSet<lopdf::ObjectId> = HashSet::new();
    let mut budget = MAX_STRUCTURE_NODES;
    let mut budget_exceeded = false;
    let budget_error = || {
        format!(
            "structure tree visit budget exceeded: detaching more than {MAX_STRUCTURE_NODES} \
             indirect structure objects (or structure elements nested deeper than \
             {MAX_STRUCTURE_DEPTH}) would be needed; refusing a partial detach that could \
             leave old page text behind"
        )
    };
    match &root_obj {
        Object::Reference(root_id) => {
            visited.insert(*root_id);
            let Some(dict) = crate::resolve_dict(doc, &root_obj) else {
                return Ok(());
            };
            let new_k = dict
                .get(b"K")
                .ok()
                .and_then(|k| {
                    detach_k_entry(
                        doc,
                        k,
                        false,
                        page_id,
                        &mut visited,
                        &mut budget,
                        &mut budget_exceeded,
                        0,
                        0,
                    )
                })
                .map(|(obj, _content)| obj);
            if budget_exceeded {
                return Err(budget_error());
            }
            let parent_tree = dict.get(b"ParentTree").cloned().ok();
            let inline_pt = parent_tree.as_ref().and_then(|pt| {
                scrub_parent_tree(doc, pt, struct_parents, &mut budget, &mut budget_exceeded)
            });
            if budget_exceeded {
                return Err(budget_error());
            }
            let mut dict = dict;
            match new_k {
                Some(k) => dict.set("K", k),
                None => {
                    let _ = dict.remove(b"K");
                }
            }
            if let Some(pt) = inline_pt {
                dict.set("ParentTree", Object::Dictionary(pt));
            }
            set_object_dict(doc, *root_id, dict);
        }
        Object::Dictionary(dict) => {
            let new_k = dict
                .get(b"K")
                .ok()
                .and_then(|k| {
                    detach_k_entry(
                        doc,
                        k,
                        false,
                        page_id,
                        &mut visited,
                        &mut budget,
                        &mut budget_exceeded,
                        0,
                        0,
                    )
                })
                .map(|(obj, _content)| obj);
            if budget_exceeded {
                return Err(budget_error());
            }
            let parent_tree = dict.get(b"ParentTree").cloned().ok();
            let inline_pt = parent_tree.as_ref().and_then(|pt| {
                scrub_parent_tree(doc, pt, struct_parents, &mut budget, &mut budget_exceeded)
            });
            if budget_exceeded {
                return Err(budget_error());
            }
            let mut dict = dict.clone();
            match new_k {
                Some(k) => dict.set("K", k),
                None => {
                    let _ = dict.remove(b"K");
                }
            }
            if let Some(pt) = inline_pt {
                dict.set("ParentTree", Object::Dictionary(pt));
            }
            if let Ok(Object::Dictionary(catalog)) = doc.get_object_mut(catalog_id) {
                catalog.set("StructTreeRoot", Object::Dictionary(dict));
            }
        }
        _ => {}
    }
    Ok(())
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

    /// N17 (unit): `transformed_quad_points` maps every corner with
    /// the rect rotation and re-orders each quad back to TL, UR, BL,
    /// LR in display space; rejects bad lengths, non-finite values,
    /// and non-quarter turns.
    #[test]
    fn transformed_quad_points_reorders_corners_n17() {
        let page = [0.0, 0.0, 612.0, 792.0];
        // TL(72,720) UR(200,720) BL(72,700) LR(200,700).
        let quad = [72.0, 720.0, 200.0, 720.0, 72.0, 700.0, 200.0, 700.0];
        assert_eq!(
            transformed_quad_points(&quad, &page, 0),
            Some(quad.to_vec())
        );
        // 90°: TL->TR(720,540) UR->BR(720,412) BL->TL(700,540)
        // LR->BL(700,412); read back as TL, UR, BL, LR:
        assert_eq!(
            transformed_quad_points(&quad, &page, 90),
            Some(vec![700.0, 540.0, 720.0, 540.0, 700.0, 412.0, 720.0, 412.0])
        );
        // 180°: (x, y) -> (612 - x, 792 - y); TL<->LR, UR<->BL swapped,
        // so new TL = old LR mapped (412,92), UR = old BL (540,92),
        // BL = old UR (412,72), LR = old TL (540,72).
        assert_eq!(
            transformed_quad_points(&quad, &page, 180),
            Some(vec![412.0, 92.0, 540.0, 92.0, 412.0, 72.0, 540.0, 72.0])
        );
        // 270°: (x, y) -> (792 - y, x); UR->TL(72,200) LR->TR(92,200)
        // TL->BL(72,72) BL->LR(92,72); read back as TL, UR, BL, LR:
        assert_eq!(
            transformed_quad_points(&quad, &page, 270),
            Some(vec![72.0, 200.0, 92.0, 200.0, 72.0, 72.0, 92.0, 72.0])
        );
        assert_eq!(transformed_quad_points(&[], &page, 90), None);
        assert_eq!(transformed_quad_points(&quad[..7], &page, 90), None);
        assert_eq!(transformed_quad_points(&quad, &page, 45), None);
        let mut bad = quad.to_vec();
        bad[3] = f64::NAN;
        assert_eq!(transformed_quad_points(&bad, &page, 90), None);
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

    /// N17 fixture: the fixture page carrying a `/Thumb` image stream
    /// and a `/PieceInfo` dictionary — both depict/describe the OLD
    /// page, so a redraw must not keep them.
    fn pdf_with_thumb_and_pieceinfo() -> Vec<u8> {
        let mut doc = lopdf::Document::load_mem(&razorpdf_core::test_fixtures::draft_status_pdf())
            .expect("load fixture");
        let page_id = doc.get_pages()[&1u32];
        let mut thumb_dict = Dictionary::new();
        thumb_dict.set("Type", Object::Name(b"XObject".to_vec()));
        thumb_dict.set("Subtype", Object::Name(b"Image".to_vec()));
        thumb_dict.set("Width", Object::Integer(1));
        thumb_dict.set("Height", Object::Integer(1));
        thumb_dict.set("ColorSpace", Object::Name(b"DeviceGray".to_vec()));
        thumb_dict.set("BitsPerComponent", Object::Integer(8));
        let thumb_id = crate::add_stream_object(&mut doc, thumb_dict, b"THUMBPIXELMARKER".to_vec());
        let mut piece_info = Dictionary::new();
        piece_info.set(
            "RZPDRPrivate",
            Object::Dictionary({
                let mut d = Dictionary::new();
                d.set(
                    "Note",
                    Object::String(b"PIECEINFOMARKERXYZ".to_vec(), lopdf::StringFormat::Literal),
                );
                d
            }),
        );
        let page = doc.get_dictionary_mut(page_id).expect("page dict");
        page.set("Thumb", Object::Reference(thumb_id));
        page.set("PieceInfo", Object::Dictionary(piece_info));
        let mut buf = Vec::new();
        doc.save_to(&mut buf).expect("serialize fixture");
        buf
    }

    /// N17: redraw replaces the page picture, so the old page's
    /// `/Thumb` and `/PieceInfo` must be dropped (and pruned) too.
    #[tokio::test]
    async fn redraw_drops_thumb_and_pieceinfo_n17() {
        let src_bytes = pdf_with_thumb_and_pieceinfo();
        let fixture = lopdf::Document::load_mem(&src_bytes).expect("load fixture");
        let fixture_page = fixture
            .get_dictionary(fixture.get_pages()[&1u32])
            .expect("page");
        assert!(
            fixture_page.get(b"Thumb").is_ok() && fixture_page.get(b"PieceInfo").is_ok(),
            "fixture must carry Thumb + PieceInfo (control)"
        );

        let src = write_pdf("n17thumb-src", &src_bytes);
        let (port, _captured, server) = spawn_mock(Scenario::Happy);
        let mut config = config_for(port);
        config.ocr = false;
        let out = temp_path("n17thumb-out");
        redraw_synthetic(&src, &out, 1, "make it blue", &config)
            .await
            .expect("redraw");
        server.join().expect("server thread");

        let doc = lopdf::Document::load(&out).expect("load output");
        let page_id = doc.get_pages()[&1u32];
        let page = doc.get_dictionary(page_id).expect("page dict");
        assert!(
            page.get(b"Thumb").is_err(),
            "redrawn page must not keep the old /Thumb: {page:?}"
        );
        assert!(
            page.get(b"PieceInfo").is_err(),
            "redrawn page must not keep the old /PieceInfo: {page:?}"
        );
        let out_bytes = std::fs::read(&out).expect("read output");
        assert!(
            !out_bytes
                .windows(b"PIECEINFOMARKERXYZ".len())
                .any(|w| w == b"PIECEINFOMARKERXYZ"),
            "old PieceInfo content must not survive in output bytes"
        );
        assert!(
            !out_bytes
                .windows(b"THUMBPIXELMARKER".len())
                .any(|w| w == b"THUMBPIXELMARKER"),
            "old Thumb pixels must not survive in output bytes"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    /// N17 fixture: a 90°-rotated page with a link annotation carrying
    /// both `/Rect` and `/QuadPoints` (TL, UR, BL, LR corners).
    fn rotated90_with_link_quadpoints_pdf() -> Vec<u8> {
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
        link.set(
            "QuadPoints",
            Object::Array(vec![
                Object::Integer(72),
                Object::Integer(720),
                Object::Integer(200),
                Object::Integer(720),
                Object::Integer(72),
                Object::Integer(700),
                Object::Integer(200),
                Object::Integer(700),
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

    fn annot_quadpoints(doc: &lopdf::Document, page_id: lopdf::ObjectId) -> Vec<f64> {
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
        let dict = crate::resolve_dict(doc, &items[0]).expect("annot dict");
        let qp = dict.get(b"QuadPoints").expect("quadpoints");
        let array = match qp {
            Object::Array(items) => items,
            Object::Reference(id) => match doc.get_object(*id).expect("qp array") {
                Object::Array(items) => items,
                other => panic!("quadpoints is {other:?}"),
            },
            other => panic!("quadpoints is {other:?}"),
        };
        array
            .iter()
            .map(|item| f64::from(item.as_float().expect("quadpoint number")))
            .collect()
    }

    /// N17: on a 90° page the annotation `/QuadPoints` must move with
    /// `/Rect` into display coordinates, keeping the spec corner order
    /// (TL, UR, BL, LR) in the new space. Point map on the 612x792 box
    /// is `(x, y) -> (y, 612 - x)`, so old TL(72,720)->TR(720,540),
    /// UR(200,720)->BR(720,412), BL(72,700)->TL(700,540),
    /// LR(200,700)->BL(700,412); in TL,UR,BL,LR order that is
    /// `[700 540 720 540 700 412 720 412]`.
    #[tokio::test]
    async fn redraw_rotated_page_remaps_annotation_quadpoints_n17() {
        let src_bytes = rotated90_with_link_quadpoints_pdf();
        let fixture = lopdf::Document::load_mem(&src_bytes).expect("load fixture");
        assert_eq!(
            annot_quadpoints(&fixture, fixture.get_pages()[&1u32]),
            vec![72.0, 720.0, 200.0, 720.0, 72.0, 700.0, 200.0, 700.0],
            "fixture quadpoints (control)"
        );

        let src = write_pdf("n17qp-src", &src_bytes);
        let (port, _captured, server) = spawn_mock(Scenario::Happy);
        let mut config = config_for(port);
        config.ocr = false;
        let out = temp_path("n17qp-out");
        redraw_synthetic(&src, &out, 1, "make it blue", &config)
            .await
            .expect("redraw rotated");
        server.join().expect("server thread");

        let doc = lopdf::Document::load(&out).expect("load output");
        let page_id = doc.get_pages()[&1u32];
        assert_eq!(
            annot_rect(&doc, page_id),
            [700.0, 412.0, 720.0, 540.0],
            "rect remap (existing N14 behaviour, control)"
        );
        assert_eq!(
            annot_quadpoints(&doc, page_id),
            vec![700.0, 540.0, 720.0, 540.0, 700.0, 412.0, 720.0, 412.0],
            "quadpoints must be remapped into display coordinates in TL,UR,BL,LR order"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    /// N17 fixture: a structure tree where one element (and its child)
    /// is tied to the page being redrawn, with `/ActualText` and
    /// marked-content `/K` entries describing the OLD content, plus an
    /// untied element that must survive untouched.
    fn pdf_with_structure_tree() -> Vec<u8> {
        let mut doc = lopdf::Document::load_mem(&razorpdf_core::test_fixtures::draft_status_pdf())
            .expect("load fixture");
        let page_id = doc.get_pages()[&1u32];
        // The redrawn page's /StructParents key is ParentTree key 0
        // below (N7): only that key may be removed on redraw.
        if let Ok(page) = doc.get_dictionary_mut(page_id) {
            page.set("StructParents", Object::Integer(0));
        }
        let actual = |text: &[u8]| Object::String(text.to_vec(), lopdf::StringFormat::Literal);

        let mut child = Dictionary::new();
        child.set("Type", Object::Name(b"StructElem".to_vec()));
        child.set("Pg", Object::Reference(page_id));
        child.set("ActualText", actual(b"OLDCHILDACTUAL"));
        child.set("K", Object::Integer(2));
        let child_id = doc.add_object(Object::Dictionary(child));

        // No-/Pg child under the tied parent: inherits the tie from
        // its enclosing element, so its /ActualText, bare MCID and
        // nested no-/Pg MCR must all detach on redraw.
        let mut nopg_mcr = Dictionary::new();
        nopg_mcr.set("Type", Object::Name(b"MCR".to_vec()));
        nopg_mcr.set("MCID", Object::Integer(6));
        nopg_mcr.set("ActualText", actual(b"OLDNOPGMCR"));
        let mut nopg_child = Dictionary::new();
        nopg_child.set("Type", Object::Name(b"StructElem".to_vec()));
        nopg_child.set("ActualText", actual(b"OLDNOPGACTUAL"));
        nopg_child.set(
            "K",
            Object::Array(vec![Object::Integer(5), Object::Dictionary(nopg_mcr)]),
        );
        let nopg_child_id = doc.add_object(Object::Dictionary(nopg_child));

        // Sibling whose /Pg names another page: stays untied even
        // under the tied parent (control).
        let mut other_page = Dictionary::new();
        other_page.set("Type", Object::Name(b"Page".to_vec()));
        let other_page_id = doc.add_object(Object::Dictionary(other_page));
        let mut other_pg_child = Dictionary::new();
        other_pg_child.set("Type", Object::Name(b"StructElem".to_vec()));
        other_pg_child.set("Pg", Object::Reference(other_page_id));
        other_pg_child.set("ActualText", actual(b"KEPTOTHERPG"));
        other_pg_child.set("K", Object::Integer(9));
        let other_pg_child_id = doc.add_object(Object::Dictionary(other_pg_child));

        let mut mcr = Dictionary::new();
        mcr.set("Type", Object::Name(b"MCR".to_vec()));
        mcr.set("Pg", Object::Reference(page_id));
        mcr.set("MCID", Object::Integer(3));
        mcr.set("ActualText", actual(b"OLDINDIRECTACTUAL"));
        let mcr_id = doc.add_object(Object::Dictionary(mcr));

        let mut tied = Dictionary::new();
        tied.set("Type", Object::Name(b"StructElem".to_vec()));
        tied.set("Pg", Object::Reference(page_id));
        tied.set("ActualText", actual(b"OLDSTRUCTACTUAL"));
        tied.set("Alt", actual(b"OLDSTRUCTALT"));
        tied.set("E", actual(b"OLDEXPANSIONTEXT"));
        let mut direct_mcr = Dictionary::new();
        direct_mcr.set("Type", Object::Name(b"MCR".to_vec()));
        direct_mcr.set("Pg", Object::Reference(page_id));
        direct_mcr.set("MCID", Object::Integer(1));
        direct_mcr.set("ActualText", actual(b"OLDMCRACTUAL"));
        tied.set(
            "K",
            Object::Array(vec![
                Object::Integer(0),
                Object::Dictionary(direct_mcr),
                Object::Reference(mcr_id),
                Object::Reference(child_id),
                Object::Reference(nopg_child_id),
                Object::Reference(other_pg_child_id),
            ]),
        );
        let tied_id = doc.add_object(Object::Dictionary(tied));

        let mut kept = Dictionary::new();
        kept.set("Type", Object::Name(b"StructElem".to_vec()));
        kept.set("ActualText", actual(b"KEPTSTRUCTACTUAL"));
        kept.set("Alt", actual(b"KEPTSTRUCTALT"));
        kept.set("K", Object::Integer(7));
        let kept_id = doc.add_object(Object::Dictionary(kept));

        let mut parent_tree = Dictionary::new();
        parent_tree.set(
            "Nums",
            Object::Array(vec![
                Object::Integer(0),
                Object::Array(vec![Object::Reference(tied_id)]),
                Object::Integer(1),
                Object::Array(vec![Object::Reference(kept_id)]),
            ]),
        );
        let parent_tree_id = doc.add_object(Object::Dictionary(parent_tree));

        let mut root = Dictionary::new();
        root.set("Type", Object::Name(b"StructTreeRoot".to_vec()));
        root.set(
            "K",
            Object::Array(vec![Object::Reference(tied_id), Object::Reference(kept_id)]),
        );
        root.set("ParentTree", Object::Reference(parent_tree_id));
        let root_id = doc.add_object(Object::Dictionary(root));
        if let Ok(catalog) = doc.catalog_mut() {
            catalog.set("StructTreeRoot", Object::Reference(root_id));
        }
        let mut buf = Vec::new();
        doc.save_to(&mut buf).expect("serialize fixture");
        buf
    }

    /// N17: redraw destroys the old page content, so structure entries
    /// tied to that page must be detached — `/Pg` and `/ActualText`
    /// removed, MCID/MCR `/K` entries for the old content dropped, and
    /// the `/ParentTree` pair for the page removed — while the untied
    /// element and its ParentTree pair survive.
    #[tokio::test]
    async fn redraw_detaches_structure_entries_for_redrawn_page_n17() {
        let src_bytes = pdf_with_structure_tree();
        let fixture = lopdf::Document::load_mem(&src_bytes).expect("load fixture");
        assert!(
            src_bytes
                .windows(b"OLDSTRUCTACTUAL".len())
                .any(|w| w == b"OLDSTRUCTACTUAL"),
            "fixture must carry the old ActualText (control)"
        );
        let _ = &fixture;

        let src = write_pdf("n17st-src", &src_bytes);
        let (port, _captured, server) = spawn_mock(Scenario::Happy);
        let mut config = config_for(port);
        config.ocr = false;
        let out = temp_path("n17st-out");
        redraw_synthetic(&src, &out, 1, "make it blue", &config)
            .await
            .expect("redraw");
        server.join().expect("server thread");

        let out_bytes = std::fs::read(&out).expect("read output");
        let surviving: Vec<&str> = [
            &b"OLDSTRUCTACTUAL"[..],
            b"OLDMCRACTUAL",
            b"OLDINDIRECTACTUAL",
            b"OLDCHILDACTUAL",
            b"OLDSTRUCTALT",
            b"OLDEXPANSIONTEXT",
            b"OLDNOPGACTUAL",
            b"OLDNOPGMCR",
        ]
        .iter()
        .filter(|marker| out_bytes.windows(marker.len()).any(|w| w == **marker))
        .map(|marker| std::str::from_utf8(marker).expect("marker is ascii"))
        .collect();
        assert!(
            surviving.is_empty(),
            "old structure texts must not survive redraw, survived: {surviving:?}"
        );
        assert!(
            out_bytes
                .windows(b"KEPTSTRUCTACTUAL".len())
                .any(|w| w == b"KEPTSTRUCTACTUAL"),
            "untied structure element must survive redraw"
        );
        assert!(
            out_bytes
                .windows(b"KEPTSTRUCTALT".len())
                .any(|w| w == b"KEPTSTRUCTALT"),
            "untied element /Alt must survive redraw (control)"
        );
        assert!(
            out_bytes
                .windows(b"KEPTOTHERPG".len())
                .any(|w| w == b"KEPTOTHERPG"),
            "sibling tied to another page must survive redraw (control)"
        );

        let doc = lopdf::Document::load(&out).expect("load output");
        let page_id = doc.get_pages()[&1u32];
        let catalog = doc.catalog().expect("catalog");
        let root = crate::resolve_dict(&doc, catalog.get(b"StructTreeRoot").expect("root"))
            .expect("struct root dict");
        let root_k = match root.get(b"K").expect("root K") {
            Object::Array(items) => items.clone(),
            other => vec![other.clone()],
        };
        assert_eq!(root_k.len(), 2, "both structure elements stay in the tree");
        let tied = crate::resolve_dict(&doc, &root_k[0]).expect("tied elem dict");
        assert!(
            tied.get(b"Pg").is_err(),
            "tied element must lose /Pg to the redrawn page: {tied:?}"
        );
        assert!(
            tied.get(b"ActualText").is_err(),
            "tied element must lose /ActualText: {tied:?}"
        );
        assert!(
            tied.get(b"Alt").is_err(),
            "tied element must lose /Alt: {tied:?}"
        );
        assert!(
            tied.get(b"E").is_err(),
            "tied element must lose /E: {tied:?}"
        );
        let tied_k = match tied.get(b"K") {
            Ok(Object::Array(items)) => items.clone(),
            Ok(other) => vec![other.clone()],
            Err(_) => Vec::new(),
        };
        assert!(
            tied_k
                .iter()
                .all(|item| !matches!(item, Object::Integer(0) | Object::Integer(_))),
            "tied element must keep no bare MCID entries: {tied_k:?}"
        );
        assert!(
            tied_k.iter().any(|item| {
                crate::resolve_dict(&doc, item)
                    .and_then(|d| d.get(b"ActualText").ok().cloned())
                    .is_none()
                    && matches!(
                        crate::resolve_dict(&doc, item)
                            .and_then(|d| d.get(b"Type").cloned().ok()),
                        Some(Object::Name(ref n)) if n == b"StructElem"
                    )
            }),
            "tied child element must survive detached (structure kept, content gone): {tied_k:?}"
        );
        // The no-/Pg child inherits the tie: two detached StructElem
        // children (own-/Pg child + no-/Pg child), /K fully dropped
        // on the latter (bare MCID and nested no-/Pg MCR gone).
        let detached_children: Vec<_> = tied_k
            .iter()
            .filter_map(|item| crate::resolve_dict(&doc, item))
            .filter(|d| {
                d.get(b"ActualText").is_err()
                    && matches!(
                        d.get(b"Type").cloned().ok(),
                        Some(Object::Name(ref n)) if n == b"StructElem"
                    )
            })
            .collect();
        assert_eq!(
            detached_children.len(),
            2,
            "own-/Pg child and inherited no-/Pg child must both detach: {tied_k:?}"
        );
        // The /Pg=other-page sibling stays untied under the tied parent.
        let other_pg = tied_k
            .iter()
            .filter_map(|item| crate::resolve_dict(&doc, item))
            .find(|d| d.get(b"ActualText").is_ok())
            .expect("other-page sibling must survive with its ActualText");
        let other_k = match other_pg.get(b"K") {
            Ok(Object::Array(items)) => items.clone(),
            Ok(other) => vec![other.clone()],
            Err(_) => Vec::new(),
        };
        assert!(
            other_k
                .iter()
                .any(|item| matches!(item, Object::Integer(9))),
            "other-page sibling keeps its bare MCID: {other_k:?}"
        );
        let kept = crate::resolve_dict(&doc, &root_k[1]).expect("kept elem dict");
        assert!(
            kept.get(b"ActualText").is_ok(),
            "untied element keeps its ActualText: {kept:?}"
        );

        // ParentTree: the pair pointing at the tied element is gone,
        // the untied pair remains.
        let parent_tree = crate::resolve_dict(&doc, root.get(b"ParentTree").expect("parent tree"))
            .expect("parent tree dict");
        let nums = match parent_tree.get(b"Nums").expect("nums") {
            Object::Array(items) => items.clone(),
            Object::Reference(id) => match doc.get_object(*id).expect("nums array") {
                Object::Array(items) => items.clone(),
                other => panic!("Nums is {other:?}"),
            },
            other => panic!("Nums is {other:?}"),
        };
        let keys: Vec<i64> = nums
            .iter()
            .step_by(2)
            .map(|item| item.as_i64().expect("parent tree key"))
            .collect();
        assert!(
            !keys.contains(&0),
            "ParentTree pair for redrawn page must be detached: {keys:?}"
        );
        assert!(
            keys.contains(&1),
            "untied ParentTree pair must remain: {keys:?}"
        );
        assert!(
            tied.get(b"Pg").is_err() && page_id.0 > 0,
            "redrawn page id sanity (control)"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    /// N6 fixture: a structure element with `/ActualText`/`/Alt`, no
    /// `/Pg`, whose only tie to the page is a direct MCR child naming
    /// it (one typed, one carrying only the spec `/MCID` key and no
    /// `/Type`). Both MCRs must drop out and the element must count
    /// as tied, so its old text cannot survive.
    fn pdf_with_mcr_only_structure() -> Vec<u8> {
        let mut doc = lopdf::Document::load_mem(&razorpdf_core::test_fixtures::draft_status_pdf())
            .expect("load fixture");
        let page_id = doc.get_pages()[&1u32];
        if let Ok(page) = doc.get_dictionary_mut(page_id) {
            page.set("StructParents", Object::Integer(0));
        }
        let actual = |text: &[u8]| Object::String(text.to_vec(), lopdf::StringFormat::Literal);
        let mut mcr_typed = Dictionary::new();
        mcr_typed.set("Type", Object::Name(b"MCR".to_vec()));
        mcr_typed.set("Pg", Object::Reference(page_id));
        mcr_typed.set("MCID", Object::Integer(0));
        mcr_typed.set("ActualText", actual(b"OLDMCRONE"));
        let mut mcr_untyped = Dictionary::new();
        mcr_untyped.set("Pg", Object::Reference(page_id));
        mcr_untyped.set("MCID", Object::Integer(1));
        mcr_untyped.set("ActualText", actual(b"OLDMCRTWO"));
        let mut elem = Dictionary::new();
        elem.set("Type", Object::Name(b"StructElem".to_vec()));
        elem.set("ActualText", actual(b"OLDMCRONLYACTUAL"));
        elem.set("Alt", actual(b"OLDMCRONLYALT"));
        elem.set(
            "K",
            Object::Array(vec![
                Object::Dictionary(mcr_typed),
                Object::Dictionary(mcr_untyped),
            ]),
        );
        let elem_id = doc.add_object(Object::Dictionary(elem));

        // Second element: same shape but its `/K` is an indirect
        // array holding the MCR — still a direct MCR child.
        let mut mcr3 = Dictionary::new();
        mcr3.set("Type", Object::Name(b"MCR".to_vec()));
        mcr3.set("Pg", Object::Reference(page_id));
        mcr3.set("MCID", Object::Integer(9));
        mcr3.set("ActualText", actual(b"OLDMCRINDKTEXT"));
        let k_array_id = doc.add_object(Object::Array(vec![Object::Dictionary(mcr3)]));
        let mut elem2 = Dictionary::new();
        elem2.set("Type", Object::Name(b"StructElem".to_vec()));
        elem2.set("ActualText", actual(b"OLDMCRINDKACTUAL"));
        elem2.set("K", Object::Reference(k_array_id));
        let elem2_id = doc.add_object(Object::Dictionary(elem2));
        let mut parent_tree = Dictionary::new();
        parent_tree.set(
            "Nums",
            Object::Array(vec![
                Object::Integer(0),
                Object::Array(vec![Object::Reference(elem_id)]),
            ]),
        );
        let parent_tree_id = doc.add_object(Object::Dictionary(parent_tree));
        let mut root = Dictionary::new();
        root.set("Type", Object::Name(b"StructTreeRoot".to_vec()));
        root.set(
            "K",
            Object::Array(vec![
                Object::Reference(elem_id),
                Object::Reference(elem2_id),
            ]),
        );
        root.set("ParentTree", Object::Reference(parent_tree_id));
        let root_id = doc.add_object(Object::Dictionary(root));
        if let Ok(catalog) = doc.catalog_mut() {
            catalog.set("StructTreeRoot", Object::Reference(root_id));
        }
        let mut buf = Vec::new();
        doc.save_to(&mut buf).expect("serialize fixture");
        buf
    }

    /// N6 (opus-review §3): an element tied only through a direct MCR
    /// child must detach (`/ActualText`/`/Alt` stripped, MCR dropped),
    /// including an MCR spelled with the spec `/MCID` key and no `/Type`.
    #[tokio::test]
    async fn redraw_detaches_mcr_only_structure_element_n6() {
        let src_bytes = pdf_with_mcr_only_structure();
        assert!(
            src_bytes
                .windows(b"OLDMCRONLYACTUAL".len())
                .any(|w| w == b"OLDMCRONLYACTUAL"),
            "fixture must carry the old ActualText (control)"
        );
        let src = write_pdf("n6mcr-src", &src_bytes);
        let (port, _captured, server) = spawn_mock(Scenario::Happy);
        let mut config = config_for(port);
        config.ocr = false;
        let out = temp_path("n6mcr-out");
        redraw_synthetic(&src, &out, 1, "make it blue", &config)
            .await
            .expect("redraw");
        server.join().expect("server thread");
        let out_bytes = std::fs::read(&out).expect("read output");
        for marker in [
            &b"OLDMCRONLYACTUAL"[..],
            b"OLDMCRONLYALT",
            b"OLDMCRONE",
            b"OLDMCRTWO",
            b"OLDMCRINDKACTUAL",
            b"OLDMCRINDKTEXT",
        ] {
            assert!(
                !out_bytes.windows(marker.len()).any(|w| w == marker),
                "MCR-only tied text {marker:?} must not survive redraw"
            );
        }
        let doc = lopdf::Document::load(&out).expect("load output");
        let catalog = doc.catalog().expect("catalog");
        let root = crate::resolve_dict(&doc, catalog.get(b"StructTreeRoot").expect("root"))
            .expect("struct root dict");
        let root_k = match root.get(b"K").expect("root K") {
            Object::Array(items) => items.clone(),
            other => vec![other.clone()],
        };
        let elem = crate::resolve_dict(&doc, &root_k[0]).expect("elem dict");
        assert!(
            elem.get(b"ActualText").is_err() && elem.get(b"Alt").is_err(),
            "MCR-only tied element must lose ActualText/Alt: {elem:?}"
        );
        let elem_k = match elem.get(b"K") {
            Ok(Object::Array(items)) => items.clone(),
            Ok(other) => vec![other.clone()],
            Err(_) => Vec::new(),
        };
        assert!(
            elem_k.is_empty(),
            "both direct MCR children must drop out of /K: {elem_k:?}"
        );
        // The indirect-/K-array element ties the same way, and its
        // (now empty) /K array object carries no MCR any more.
        let elem2 = crate::resolve_dict(&doc, &root_k[1]).expect("second elem dict");
        assert!(
            elem2.get(b"ActualText").is_err(),
            "indirect-K MCR-only element must lose ActualText: {elem2:?}"
        );
        let elem2_k = match elem2.get(b"K") {
            Ok(Object::Array(items)) => items.clone(),
            Ok(Object::Reference(id)) => match doc.get_object(*id).expect("elem2 K array") {
                Object::Array(items) => items.clone(),
                other => panic!("elem2 K is {other:?}"),
            },
            Ok(other) => panic!("elem2 K is {other:?}"),
            Err(_) => Vec::new(),
        };
        assert!(
            elem2_k.is_empty(),
            "MCR in indirect /K array must drop out: {elem2_k:?}"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    /// N6 fixture: more indirect structure objects than the visit
    /// budget before the redrawn page's element, so detaching cannot
    /// complete within the cap.
    fn pdf_with_structure_over_budget() -> Vec<u8> {
        let mut doc = lopdf::Document::load_mem(&razorpdf_core::test_fixtures::draft_status_pdf())
            .expect("load fixture");
        let page_id = doc.get_pages()[&1u32];
        let actual = |text: &[u8]| Object::String(text.to_vec(), lopdf::StringFormat::Literal);
        let mut k: Vec<Object> = Vec::new();
        for _ in 0..(MAX_STRUCTURE_NODES + 5) {
            let mut dummy = Dictionary::new();
            dummy.set("Type", Object::Name(b"StructElem".to_vec()));
            dummy.set("K", Object::Integer(0));
            k.push(Object::Reference(doc.add_object(Object::Dictionary(dummy))));
        }
        let mut target = Dictionary::new();
        target.set("Type", Object::Name(b"StructElem".to_vec()));
        target.set("Pg", Object::Reference(page_id));
        target.set("ActualText", actual(b"OLDBUDGETTARGET"));
        target.set("K", Object::Integer(0));
        k.push(Object::Reference(
            doc.add_object(Object::Dictionary(target)),
        ));
        let mut root = Dictionary::new();
        root.set("Type", Object::Name(b"StructTreeRoot".to_vec()));
        root.set("K", Object::Array(k));
        let root_id = doc.add_object(Object::Dictionary(root));
        if let Ok(catalog) = doc.catalog_mut() {
            catalog.set("StructTreeRoot", Object::Reference(root_id));
        }
        let mut buf = Vec::new();
        doc.save_to(&mut buf).expect("serialize fixture");
        buf
    }

    /// N6 (opus-review §3): exhausting the structure-visit budget
    /// must be a typed error naming the budget (and write no output),
    /// not a silent partial detach.
    #[tokio::test]
    async fn redraw_structure_budget_exceeded_is_typed_error_n6() {
        let src_bytes = pdf_with_structure_over_budget();
        let fixture = lopdf::Document::load_mem(&src_bytes).expect("load fixture");
        let catalog = fixture.catalog().expect("catalog");
        let root = crate::resolve_dict(&fixture, catalog.get(b"StructTreeRoot").expect("root"))
            .expect("struct root dict");
        let root_k_len = match root.get(b"K").expect("root K") {
            Object::Array(items) => items.len(),
            other => panic!("root K is {other:?}"),
        };
        assert!(
            root_k_len > MAX_STRUCTURE_NODES,
            "fixture must exceed the structure budget before the target element: {root_k_len}"
        );
        let src = write_pdf("n6budget-src", &src_bytes);
        let (port, captured, server) = spawn_mock(Scenario::Happy);
        let mut config = config_for(port);
        config.ocr = false;
        let out = temp_path("n6budget-out");
        let err = redraw_synthetic(&src, &out, 1, "make it blue", &config)
            .await
            .expect_err("structure budget exhaustion must error, not silently stop");
        // 0.4.8 N8: the budget check runs before the endpoint call,
        // so the mock is never served -- release its listener.
        release_unserved_mock(port);
        server.join().expect("server thread");
        assert!(
            lock(&captured).is_empty(),
            "endpoint must not be called when the structure budget check fails first"
        );
        let message = err.to_string();
        assert!(
            message.contains("structure") && message.contains("budget"),
            "error must name the structure budget cause: {message}"
        );
        assert!(
            !out.exists(),
            "no output may be written when the budget error fires"
        );
        let _ = std::fs::remove_file(&src);
    }

    /// N7 fixture: a paragraph tied to page 1 (`/Pg` page 1, redrawn)
    /// that also carries an MCR on page 2, so both ParentTree keys 0
    /// (page 1 /StructParents) and 1 (page 2) reference the paragraph.
    /// `kids` selects a `/Kids` number tree over a flat `/Nums` tree.
    fn pdf_with_cross_page_paragraph(kids: bool) -> Vec<u8> {
        let mut doc = lopdf::Document::load_mem(&razorpdf_core::test_fixtures::draft_status_pdf())
            .expect("load fixture");
        let page_id = doc.get_pages()[&1u32];
        if let Ok(page) = doc.get_dictionary_mut(page_id) {
            page.set("StructParents", Object::Integer(0));
        }
        let actual = |text: &[u8]| Object::String(text.to_vec(), lopdf::StringFormat::Literal);
        let mut other_page = Dictionary::new();
        other_page.set("Type", Object::Name(b"Page".to_vec()));
        let other_page_id = doc.add_object(Object::Dictionary(other_page));
        let mut mcr2 = Dictionary::new();
        mcr2.set("Type", Object::Name(b"MCR".to_vec()));
        mcr2.set("Pg", Object::Reference(other_page_id));
        mcr2.set("MCID", Object::Integer(4));
        mcr2.set("ActualText", actual(b"OLDCROSSMCR2"));
        let mut para = Dictionary::new();
        para.set("Type", Object::Name(b"StructElem".to_vec()));
        para.set("Pg", Object::Reference(page_id));
        para.set("ActualText", actual(b"OLDCROSSPAGE"));
        para.set(
            "K",
            Object::Array(vec![Object::Dictionary(mcr2), Object::Integer(3)]),
        );
        let para_id = doc.add_object(Object::Dictionary(para));
        let mut kept = Dictionary::new();
        kept.set("Type", Object::Name(b"StructElem".to_vec()));
        kept.set("ActualText", actual(b"KEPTCROSS"));
        kept.set("K", Object::Integer(7));
        let kept_id = doc.add_object(Object::Dictionary(kept));
        let pair = |key: i64, elem: lopdf::ObjectId| {
            vec![
                Object::Integer(key),
                Object::Array(vec![Object::Reference(elem)]),
            ]
        };
        let mut parent_tree = Dictionary::new();
        if kids {
            let mut leaf1 = Dictionary::new();
            leaf1.set(
                "Limits",
                Object::Array(vec![Object::Integer(0), Object::Integer(1)]),
            );
            let mut nums1 = pair(0, para_id);
            nums1.extend(pair(1, para_id));
            leaf1.set("Nums", Object::Array(nums1));
            let leaf1_id = doc.add_object(Object::Dictionary(leaf1));
            let mut leaf2 = Dictionary::new();
            leaf2.set(
                "Limits",
                Object::Array(vec![Object::Integer(2), Object::Integer(2)]),
            );
            leaf2.set("Nums", Object::Array(pair(2, kept_id)));
            parent_tree.set(
                "Limits",
                Object::Array(vec![Object::Integer(0), Object::Integer(2)]),
            );
            parent_tree.set(
                "Kids",
                Object::Array(vec![Object::Reference(leaf1_id), Object::Dictionary(leaf2)]),
            );
        } else {
            let mut nums = pair(0, para_id);
            nums.extend(pair(1, para_id));
            nums.extend(pair(2, kept_id));
            parent_tree.set("Nums", Object::Array(nums));
        }
        let parent_tree_id = doc.add_object(Object::Dictionary(parent_tree));
        let mut root = Dictionary::new();
        root.set("Type", Object::Name(b"StructTreeRoot".to_vec()));
        root.set(
            "K",
            Object::Array(vec![Object::Reference(para_id), Object::Reference(kept_id)]),
        );
        root.set("ParentTree", Object::Reference(parent_tree_id));
        let root_id = doc.add_object(Object::Dictionary(root));
        if let Ok(catalog) = doc.catalog_mut() {
            catalog.set("StructTreeRoot", Object::Reference(root_id));
        }
        let mut buf = Vec::new();
        doc.save_to(&mut buf).expect("serialize fixture");
        buf
    }

    fn nums_keys(doc: &lopdf::Document, dict: &Dictionary) -> Vec<i64> {
        let nums = numbers_items(doc, dict.get(b"Nums").expect("nums")).expect("nums array");
        nums.iter()
            .step_by(2)
            .map(|item| item.as_i64().expect("parent tree key"))
            .collect()
    }

    fn output_parent_tree(doc: &lopdf::Document) -> Dictionary {
        let catalog = doc.catalog().expect("catalog");
        let root = crate::resolve_dict(doc, catalog.get(b"StructTreeRoot").expect("root"))
            .expect("struct root dict");
        crate::resolve_dict(doc, root.get(b"ParentTree").expect("parent tree"))
            .expect("parent tree dict")
    }

    /// N7 (opus-review §3): redrawing page 1 removes only ParentTree
    /// key 0 (page 1's `/StructParents`); key 1 still references the
    /// (detached) paragraph, so page 2 keeps its structure mapping.
    #[tokio::test]
    async fn redraw_parent_tree_keeps_other_pages_keys_n7() {
        for kids in [false, true] {
            let src_bytes = pdf_with_cross_page_paragraph(kids);
            let tag = if kids { "n7kids" } else { "n7nums" };
            let src = write_pdf(tag, &src_bytes);
            let (port, _captured, server) = spawn_mock(Scenario::Happy);
            let mut config = config_for(port);
            config.ocr = false;
            let out = temp_path(tag);
            redraw_synthetic(&src, &out, 1, "make it blue", &config)
                .await
                .expect("redraw");
            server.join().expect("server thread");
            let doc = lopdf::Document::load(&out).expect("load output");
            let parent_tree = output_parent_tree(&doc);
            if kids {
                let kids_arr = match parent_tree.get(b"Kids").expect("kids") {
                    Object::Array(items) => items.clone(),
                    other => panic!("Kids is {other:?}"),
                };
                assert_eq!(kids_arr.len(), 2, "both Kids leaves stay: {kids_arr:?}");
                let leaf1 = crate::resolve_dict(&doc, &kids_arr[0]).expect("leaf1");
                assert_eq!(
                    nums_keys(&doc, &leaf1),
                    vec![1],
                    "Kids leaf: only redrawn page key 0 removed, page-2 key 1 kept"
                );
                let leaf2 = crate::resolve_dict(&doc, &kids_arr[1]).expect("leaf2");
                assert_eq!(
                    nums_keys(&doc, &leaf2),
                    vec![2],
                    "Kids leaf2 keys untouched"
                );
                // `/Limits` must follow the removals: leaf1 lost key 0
                // (was [0 1], now only key 1) and the root lost key 0
                // (was [0 2], now [1 2]).
                let limits_of = |dict: &Dictionary| -> Vec<i64> {
                    match dict.get(b"Limits").expect("limits") {
                        Object::Array(items) => items
                            .iter()
                            .map(|item| item.as_i64().expect("limit bound"))
                            .collect(),
                        other => panic!("Limits is {other:?}"),
                    }
                };
                assert_eq!(
                    limits_of(&leaf1),
                    vec![1, 1],
                    "leaf Limits must shrink after key 0 removal"
                );
                assert_eq!(
                    limits_of(&parent_tree),
                    vec![1, 2],
                    "root Limits must follow the removal in its Kids subtree"
                );
            } else {
                assert_eq!(
                    nums_keys(&doc, &parent_tree),
                    vec![1, 2],
                    "only redrawn page key 0 removed; keys 1 and 2 kept"
                );
            }
            let _ = std::fs::remove_file(&src);
            let _ = std::fs::remove_file(&out);
        }
    }

    fn annots_of(doc: &lopdf::Document, page_id: lopdf::ObjectId) -> Vec<Dictionary> {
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
        items
            .iter()
            .map(|item| crate::resolve_dict(doc, item).expect("annot dict"))
            .collect()
    }

    fn annot_by_subtype<'a>(annots: &'a [Dictionary], subtype: &[u8]) -> &'a Dictionary {
        annots
            .iter()
            .find(|dict| matches!(dict.get(b"Subtype"), Ok(Object::Name(name)) if name == subtype))
            .unwrap_or_else(|| panic!("no annot with subtype {subtype:?}: {annots:?}"))
    }

    fn annot_numbers(doc: &lopdf::Document, dict: &Dictionary, key: &[u8]) -> Vec<f64> {
        numbers_from_object(doc, dict.get(key).expect("annot numbers key"))
            .expect("annot numbers parse")
    }

    /// P3 fixture: a 90°-rotated page with Ink, Polygon and Line
    /// annotations carrying `/InkList`, `/Vertices` and `/L`, plus a
    /// stale page `/Metadata` stream describing the old content.
    fn rotated90_with_point_list_annots_pdf() -> Vec<u8> {
        let mut doc = lopdf::Document::load_mem(&razorpdf_core::test_fixtures::draft_status_pdf())
            .expect("load fixture");
        let page_id = doc.get_pages()[&1u32];
        let nums = |values: &[i64]| -> Object {
            Object::Array(
                values
                    .iter()
                    .map(|v| Object::Integer(*v))
                    .collect::<Vec<_>>(),
            )
        };
        let rect = nums(&[72, 700, 200, 720]);
        let mut ink = Dictionary::new();
        ink.set("Type", Object::Name(b"Annot".to_vec()));
        ink.set("Subtype", Object::Name(b"Ink".to_vec()));
        ink.set("Rect", rect.clone());
        ink.set("InkList", Object::Array(vec![nums(&[72, 700, 200, 720])]));
        let ink_id = doc.add_object(Object::Dictionary(ink));
        let mut poly = Dictionary::new();
        poly.set("Type", Object::Name(b"Annot".to_vec()));
        poly.set("Subtype", Object::Name(b"Polygon".to_vec()));
        poly.set("Rect", rect.clone());
        poly.set("Vertices", nums(&[72, 700, 200, 720, 100, 650]));
        let poly_id = doc.add_object(Object::Dictionary(poly));
        let mut line = Dictionary::new();
        line.set("Type", Object::Name(b"Annot".to_vec()));
        line.set("Subtype", Object::Name(b"Line".to_vec()));
        line.set("Rect", rect.clone());
        line.set("L", nums(&[72, 700, 200, 720]));
        let line_id = doc.add_object(Object::Dictionary(line));
        // FreeText callout line `/CL` is a point list like `/L` and
        // must rotate with the page too (P3).
        let mut freetext = Dictionary::new();
        freetext.set("Type", Object::Name(b"Annot".to_vec()));
        freetext.set("Subtype", Object::Name(b"FreeText".to_vec()));
        freetext.set("Rect", rect.clone());
        freetext.set("CL", nums(&[72, 700, 200, 720]));
        let freetext_id = doc.add_object(Object::Dictionary(freetext));
        let mut meta_dict = Dictionary::new();
        meta_dict.set("Type", Object::Name(b"Metadata".to_vec()));
        meta_dict.set("Subtype", Object::Name(b"XML".to_vec()));
        let meta_id =
            crate::add_stream_object(&mut doc, meta_dict, b"<xmp>OLDMETADATA</xmp>".to_vec());
        let page = doc.get_dictionary_mut(page_id).expect("page dict");
        page.set("Rotate", Object::Integer(90));
        page.set(
            "Annots",
            Object::Array(vec![
                Object::Reference(ink_id),
                Object::Reference(poly_id),
                Object::Reference(line_id),
                Object::Reference(freetext_id),
            ]),
        );
        page.set("Metadata", Object::Reference(meta_id));
        let mut buf = Vec::new();
        doc.save_to(&mut buf).expect("serialize fixture");
        buf
    }

    /// P3 (opus-review §3): on a 90° redraw, `/InkList`, `/Vertices`
    /// and `/L` rotate with `/Rect` (point map `(x, y) -> (y, 612 - x)`
    /// on the 612x792 box) and the stale page `/Metadata` is dropped.
    #[tokio::test]
    async fn redraw_rotated_page_remaps_point_lists_and_drops_metadata_p3() {
        let src_bytes = rotated90_with_point_list_annots_pdf();
        let fixture = lopdf::Document::load_mem(&src_bytes).expect("load fixture");
        let fixture_page = fixture
            .get_dictionary(fixture.get_pages()[&1u32])
            .expect("page");
        assert!(
            fixture_page.get(b"Metadata").is_ok(),
            "fixture must carry page Metadata (control)"
        );
        let src = write_pdf("p3lists-src", &src_bytes);
        let (port, _captured, server) = spawn_mock(Scenario::Happy);
        let mut config = config_for(port);
        config.ocr = false;
        let out = temp_path("p3lists-out");
        redraw_synthetic(&src, &out, 1, "make it blue", &config)
            .await
            .expect("redraw rotated");
        server.join().expect("server thread");
        let doc = lopdf::Document::load(&out).expect("load output");
        let page_id = doc.get_pages()[&1u32];
        let page = doc.get_dictionary(page_id).expect("page dict");
        assert!(
            page.get(b"Metadata").is_err(),
            "stale page /Metadata must be dropped on redraw: {page:?}"
        );
        let out_bytes = std::fs::read(&out).expect("read output");
        assert!(
            !out_bytes
                .windows(b"OLDMETADATA".len())
                .any(|w| w == b"OLDMETADATA"),
            "old Metadata content must not survive in output bytes"
        );
        let annots = annots_of(&doc, page_id);
        let ink = annot_by_subtype(&annots, b"Ink");
        let ink_list = match ink.get(b"InkList").expect("inklist") {
            Object::Array(items) => items.clone(),
            other => panic!("InkList is {other:?}"),
        };
        assert_eq!(ink_list.len(), 1, "one Ink stroke: {ink_list:?}");
        let stroke = numbers_from_object(&doc, &ink_list[0]).expect("stroke numbers");
        assert_eq!(
            stroke,
            vec![700.0, 540.0, 720.0, 412.0],
            "InkList points must rotate with the page"
        );
        let poly = annot_by_subtype(&annots, b"Polygon");
        assert_eq!(
            annot_numbers(&doc, poly, b"Vertices"),
            vec![700.0, 540.0, 720.0, 412.0, 650.0, 512.0],
            "Vertices must rotate with the page"
        );
        let line = annot_by_subtype(&annots, b"Line");
        assert_eq!(
            annot_numbers(&doc, line, b"L"),
            vec![700.0, 540.0, 720.0, 412.0],
            "/L endpoints must rotate with the page"
        );
        let freetext = annot_by_subtype(&annots, b"FreeText");
        assert_eq!(
            annot_numbers(&doc, freetext, b"CL"),
            vec![700.0, 540.0, 720.0, 412.0],
            "FreeText /CL callout line must rotate with the page (P3)"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    /// Release a `spawn_mock` listener whose endpoint was never called
    /// (the pre-endpoint structure check fired first): one dummy
    /// connection unblocks `accept`, the handler sees EOF and exits,
    /// so `server.join()` cannot hang. A no-op when the endpoint was
    /// called (the handler already finished and the listener is gone).
    fn release_unserved_mock(port: u16) {
        let _ = std::net::TcpStream::connect(("127.0.0.1", port));
    }

    fn string_obj(text: &[u8]) -> Object {
        Object::String(text.to_vec(), lopdf::StringFormat::Literal)
    }

    fn other_page_id(doc: &mut lopdf::Document) -> lopdf::ObjectId {
        let mut other = Dictionary::new();
        other.set("Type", Object::Name(b"Page".to_vec()));
        doc.add_object(Object::Dictionary(other))
    }

    fn root_k_items(doc: &lopdf::Document) -> Vec<Object> {
        let catalog = doc.catalog().expect("catalog");
        let root = crate::resolve_dict(doc, catalog.get(b"StructTreeRoot").expect("root"))
            .expect("struct root dict");
        match root.get(b"K").expect("root K") {
            Object::Array(items) => items.clone(),
            other => vec![other.clone()],
        }
    }

    fn elem_k_dicts(doc: &lopdf::Document, elem: &Dictionary) -> Vec<Dictionary> {
        let items = match elem.get(b"K") {
            Ok(Object::Array(items)) => items.clone(),
            Ok(other) => vec![other.clone()],
            Err(_) => Vec::new(),
        };
        items
            .iter()
            .filter_map(|item| crate::resolve_dict(doc, item))
            .collect()
    }

    /// 0.4.8 N7 fixture, both directions at once: `para_a` is tied to
    /// the OTHER page by `/Pg` but carries a direct MCR for the
    /// redrawn page (the ordinary paragraph-spanning-pages shape);
    /// `para_b` is tied to the redrawn page by `/Pg` but carries an
    /// MCR for the other page.
    fn pdf_with_mcr_ties_both_directions() -> Vec<u8> {
        let mut doc = lopdf::Document::load_mem(&razorpdf_core::test_fixtures::draft_status_pdf())
            .expect("load fixture");
        let page_id = doc.get_pages()[&1u32];
        if let Ok(page) = doc.get_dictionary_mut(page_id) {
            page.set("StructParents", Object::Integer(0));
        }
        let other_id = other_page_id(&mut doc);
        let mut mcr_p = Dictionary::new();
        mcr_p.set("Type", Object::Name(b"MCR".to_vec()));
        mcr_p.set("Pg", Object::Reference(page_id));
        mcr_p.set("MCID", Object::Integer(0));
        mcr_p.set("ActualText", string_obj(b"OLDMCRP"));
        let mut para_a = Dictionary::new();
        para_a.set("Type", Object::Name(b"StructElem".to_vec()));
        para_a.set("Pg", Object::Reference(other_id));
        para_a.set("ActualText", string_obj(b"OLDPARAA"));
        para_a.set(
            "K",
            Object::Array(vec![Object::Integer(5), Object::Dictionary(mcr_p)]),
        );
        let para_a_id = doc.add_object(Object::Dictionary(para_a));
        let mut mcr_q = Dictionary::new();
        mcr_q.set("Type", Object::Name(b"MCR".to_vec()));
        mcr_q.set("Pg", Object::Reference(other_id));
        mcr_q.set("MCID", Object::Integer(4));
        mcr_q.set("ActualText", string_obj(b"KEPTMCRQ"));
        let mut para_b = Dictionary::new();
        para_b.set("Type", Object::Name(b"StructElem".to_vec()));
        para_b.set("Pg", Object::Reference(page_id));
        para_b.set("ActualText", string_obj(b"OLDPARAB"));
        para_b.set(
            "K",
            Object::Array(vec![Object::Integer(3), Object::Dictionary(mcr_q)]),
        );
        let para_b_id = doc.add_object(Object::Dictionary(para_b));
        let mut parent_tree = Dictionary::new();
        parent_tree.set(
            "Nums",
            Object::Array(vec![
                Object::Integer(0),
                Object::Array(vec![
                    Object::Reference(para_a_id),
                    Object::Reference(para_b_id),
                ]),
            ]),
        );
        let parent_tree_id = doc.add_object(Object::Dictionary(parent_tree));
        let mut root = Dictionary::new();
        root.set("Type", Object::Name(b"StructTreeRoot".to_vec()));
        root.set(
            "K",
            Object::Array(vec![
                Object::Reference(para_a_id),
                Object::Reference(para_b_id),
            ]),
        );
        root.set("ParentTree", Object::Reference(parent_tree_id));
        let root_id = doc.add_object(Object::Dictionary(root));
        if let Ok(catalog) = doc.catalog_mut() {
            catalog.set("StructTreeRoot", Object::Reference(root_id));
        }
        let mut buf = Vec::new();
        doc.save_to(&mut buf).expect("serialize fixture");
        buf
    }

    /// 0.4.8 N7 (opus-review §3, new N7): the MCR-based tie must strip
    /// only text keys, never drop another page's content: para_a keeps
    /// `/Pg` (other page) and bare MCID 5 while its redrawn-page MCR
    /// drops; para_b (reverse) loses `/Pg` and its bare MCID while
    /// keeping the other page's MCR.
    #[tokio::test]
    async fn redraw_mcr_tie_does_not_strip_other_page_content_n7_both_directions() {
        let src_bytes = pdf_with_mcr_ties_both_directions();
        assert!(
            src_bytes.windows(b"OLDMCRP".len()).any(|w| w == b"OLDMCRP"),
            "fixture must carry the redrawn-page MCR text (control)"
        );
        let src = write_pdf("048n7-src", &src_bytes);
        let (port, _captured, server) = spawn_mock(Scenario::Happy);
        let mut config = config_for(port);
        config.ocr = false;
        let out = temp_path("048n7-out");
        redraw_synthetic(&src, &out, 1, "make it blue", &config)
            .await
            .expect("redraw");
        server.join().expect("server thread");
        let out_bytes = std::fs::read(&out).expect("read output");
        for marker in [&b"OLDMCRP"[..], b"OLDPARAA", b"OLDPARAB"] {
            assert!(
                !out_bytes.windows(marker.len()).any(|w| w == marker),
                "redrawn-page structure text {marker:?} must not survive"
            );
        }
        assert!(
            out_bytes
                .windows(b"KEPTMCRQ".len())
                .any(|w| w == b"KEPTMCRQ"),
            "other page's MCR text must survive redraw"
        );
        let doc = lopdf::Document::load(&out).expect("load output");
        let root_k = root_k_items(&doc);
        assert_eq!(root_k.len(), 2, "both paragraphs stay: {root_k:?}");
        let para_a = crate::resolve_dict(&doc, &root_k[0]).expect("para_a");
        assert!(
            para_a.get(b"Pg").is_ok(),
            "para_a /Pg names ANOTHER page and must be kept: {para_a:?}"
        );
        assert!(
            para_a.get(b"ActualText").is_err(),
            "para_a MCR tie still strips /ActualText: {para_a:?}"
        );
        let a_k = match para_a.get(b"K").expect("para_a K") {
            Object::Array(items) => items.clone(),
            other => vec![other.clone()],
        };
        assert!(
            a_k.iter().any(|item| matches!(item, Object::Integer(5))),
            "para_a bare MCID for the other page must be kept: {a_k:?}"
        );
        assert!(
            !a_k.iter().any(|item| {
                matches!(
                    crate::resolve_dict(&doc, item).and_then(|d| d.get(b"Type").ok().cloned()),
                    Some(Object::Name(ref n)) if n == b"MCR"
                )
            }),
            "para_a redrawn-page MCR must drop out: {a_k:?}"
        );
        let para_b = crate::resolve_dict(&doc, &root_k[1]).expect("para_b");
        assert!(
            para_b.get(b"Pg").is_err(),
            "para_b /Pg names the redrawn page and must go: {para_b:?}"
        );
        let b_k = match para_b.get(b"K").expect("para_b K") {
            Object::Array(items) => items.clone(),
            other => vec![other.clone()],
        };
        assert!(
            !b_k.iter().any(|item| matches!(item, Object::Integer(3))),
            "para_b bare MCID for the redrawn page must drop: {b_k:?}"
        );
        assert!(
            b_k.iter().any(|item| {
                matches!(
                    crate::resolve_dict(&doc, item).and_then(|d| d.get(b"Type").ok().cloned()),
                    Some(Object::Name(ref n)) if n == b"MCR"
                )
            }),
            "para_b other-page MCR must be kept: {b_k:?}"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    /// 0.4.8 N10 fixture: an untied ancestor whose whole subtree is
    /// the redrawn page (its text keys, including `/T`, describe old
    /// content), next to a mixed ancestor whose subtree spans pages
    /// (its `/ActualText` must survive).
    fn pdf_with_ancestor_structure_text() -> Vec<u8> {
        let mut doc = lopdf::Document::load_mem(&razorpdf_core::test_fixtures::draft_status_pdf())
            .expect("load fixture");
        let page_id = doc.get_pages()[&1u32];
        if let Ok(page) = doc.get_dictionary_mut(page_id) {
            page.set("StructParents", Object::Integer(0));
        }
        let other_id = other_page_id(&mut doc);
        let mut span = Dictionary::new();
        span.set("Type", Object::Name(b"StructElem".to_vec()));
        span.set("Pg", Object::Reference(page_id));
        span.set("ActualText", string_obj(b"OLDSPANACTUAL"));
        span.set("T", string_obj(b"OLDSPANTITLE"));
        span.set("K", Object::Integer(0));
        let span_id = doc.add_object(Object::Dictionary(span));
        let mut ancestor = Dictionary::new();
        ancestor.set("Type", Object::Name(b"StructElem".to_vec()));
        ancestor.set("S", Object::Name(b"P".to_vec()));
        ancestor.set("ActualText", string_obj(b"OLDANCESTOR"));
        ancestor.set("Alt", string_obj(b"OLDANCESTORALT"));
        ancestor.set("E", string_obj(b"OLDEXPANSION"));
        ancestor.set("T", string_obj(b"OLDANCETITLE"));
        ancestor.set("K", Object::Array(vec![Object::Reference(span_id)]));
        let ancestor_id = doc.add_object(Object::Dictionary(ancestor));
        let mut span2 = Dictionary::new();
        span2.set("Type", Object::Name(b"StructElem".to_vec()));
        span2.set("Pg", Object::Reference(page_id));
        span2.set("K", Object::Integer(1));
        let span2_id = doc.add_object(Object::Dictionary(span2));
        let mut span_q = Dictionary::new();
        span_q.set("Type", Object::Name(b"StructElem".to_vec()));
        span_q.set("Pg", Object::Reference(other_id));
        span_q.set("ActualText", string_obj(b"KEPTQSPAN"));
        span_q.set("K", Object::Integer(9));
        let span_q_id = doc.add_object(Object::Dictionary(span_q));
        let mut mixed = Dictionary::new();
        mixed.set("Type", Object::Name(b"StructElem".to_vec()));
        mixed.set("ActualText", string_obj(b"KEPTMIXED"));
        mixed.set(
            "K",
            Object::Array(vec![
                Object::Reference(span2_id),
                Object::Reference(span_q_id),
            ]),
        );
        let mixed_id = doc.add_object(Object::Dictionary(mixed));
        let mut parent_tree = Dictionary::new();
        parent_tree.set(
            "Nums",
            Object::Array(vec![
                Object::Integer(0),
                Object::Array(vec![
                    Object::Reference(ancestor_id),
                    Object::Reference(mixed_id),
                ]),
            ]),
        );
        let parent_tree_id = doc.add_object(Object::Dictionary(parent_tree));
        let mut root = Dictionary::new();
        root.set("Type", Object::Name(b"StructTreeRoot".to_vec()));
        root.set(
            "K",
            Object::Array(vec![
                Object::Reference(ancestor_id),
                Object::Reference(mixed_id),
            ]),
        );
        root.set("ParentTree", Object::Reference(parent_tree_id));
        let root_id = doc.add_object(Object::Dictionary(root));
        if let Ok(catalog) = doc.catalog_mut() {
            catalog.set("StructTreeRoot", Object::Reference(root_id));
        }
        let mut buf = Vec::new();
        doc.save_to(&mut buf).expect("serialize fixture");
        buf
    }

    /// 0.4.8 N10 (partial old N6): text keys (`/ActualText`, `/Alt`,
    /// `/E`, `/T`) strip from an element whose WHOLE subtree belongs
    /// to the redrawn page even when the element itself carries no
    /// `/Pg` and no direct MCR; `/T` strips from tied elements too.
    /// A mixed-page ancestor keeps its `/ActualText`.
    #[tokio::test]
    async fn redraw_strips_ancestor_text_when_subtree_is_redrawn_n10() {
        let src_bytes = pdf_with_ancestor_structure_text();
        assert!(
            src_bytes
                .windows(b"OLDANCESTOR".len())
                .any(|w| w == b"OLDANCESTOR"),
            "fixture must carry the ancestor ActualText (control)"
        );
        let src = write_pdf("048n10-src", &src_bytes);
        let (port, _captured, server) = spawn_mock(Scenario::Happy);
        let mut config = config_for(port);
        config.ocr = false;
        let out = temp_path("048n10-out");
        redraw_synthetic(&src, &out, 1, "make it blue", &config)
            .await
            .expect("redraw");
        server.join().expect("server thread");
        let out_bytes = std::fs::read(&out).expect("read output");
        for marker in [
            &b"OLDANCESTOR"[..],
            b"OLDANCESTORALT",
            b"OLDEXPANSION",
            b"OLDANCETITLE",
            b"OLDSPANACTUAL",
            b"OLDSPANTITLE",
        ] {
            assert!(
                !out_bytes.windows(marker.len()).any(|w| w == marker),
                "old structure text {marker:?} must not survive redraw"
            );
        }
        assert!(
            out_bytes
                .windows(b"KEPTMIXED".len())
                .any(|w| w == b"KEPTMIXED"),
            "mixed-page ancestor /ActualText must survive (control)"
        );
        let doc = lopdf::Document::load(&out).expect("load output");
        let root_k = root_k_items(&doc);
        let ancestor = crate::resolve_dict(&doc, &root_k[0]).expect("ancestor");
        for key in [b"ActualText".as_slice(), b"Alt", b"E", b"T"] {
            assert!(
                ancestor.get(key).is_err(),
                "ancestor must lose /{} when its whole subtree is redrawn: {ancestor:?}",
                String::from_utf8_lossy(key)
            );
        }
        let spans = elem_k_dicts(&doc, &ancestor);
        assert_eq!(spans.len(), 1, "span stays in the tree: {spans:?}");
        assert!(
            spans[0].get(b"ActualText").is_err() && spans[0].get(b"T").is_err(),
            "tied span must lose /ActualText and /T: {:?}",
            spans[0]
        );
        let mixed = crate::resolve_dict(&doc, &root_k[1]).expect("mixed");
        assert!(
            mixed.get(b"ActualText").is_ok(),
            "mixed-page ancestor keeps its /ActualText: {mixed:?}"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    /// Chain of `depth` nested structure elements (single-reference
    /// `/K` links), innermost tied to the redrawn page by `/Pg`.
    fn pdf_with_deep_structure(depth: usize) -> Vec<u8> {
        let mut doc = lopdf::Document::load_mem(&razorpdf_core::test_fixtures::draft_status_pdf())
            .expect("load fixture");
        let page_id = doc.get_pages()[&1u32];
        if let Ok(page) = doc.get_dictionary_mut(page_id) {
            page.set("StructParents", Object::Integer(0));
        }
        let mut inner = Dictionary::new();
        inner.set("Type", Object::Name(b"StructElem".to_vec()));
        inner.set("Pg", Object::Reference(page_id));
        inner.set("ActualText", string_obj(b"OLDDEEPINNER"));
        inner.set("K", Object::Integer(0));
        let mut prev_id = doc.add_object(Object::Dictionary(inner));
        for _ in 1..depth {
            let mut elem = Dictionary::new();
            elem.set("Type", Object::Name(b"StructElem".to_vec()));
            elem.set("ActualText", string_obj(b"OLDDEEPLEVEL"));
            elem.set("K", Object::Reference(prev_id));
            prev_id = doc.add_object(Object::Dictionary(elem));
        }
        let mut parent_tree = Dictionary::new();
        parent_tree.set(
            "Nums",
            Object::Array(vec![
                Object::Integer(0),
                Object::Array(vec![Object::Reference(prev_id)]),
            ]),
        );
        let parent_tree_id = doc.add_object(Object::Dictionary(parent_tree));
        let mut root = Dictionary::new();
        root.set("Type", Object::Name(b"StructTreeRoot".to_vec()));
        root.set("K", Object::Reference(prev_id));
        root.set("ParentTree", Object::Reference(parent_tree_id));
        let root_id = doc.add_object(Object::Dictionary(root));
        if let Ok(catalog) = doc.catalog_mut() {
            catalog.set("StructTreeRoot", Object::Reference(root_id));
        }
        let mut buf = Vec::new();
        doc.save_to(&mut buf).expect("serialize fixture");
        buf
    }

    /// 0.4.8 N8: the depth cap counts ELEMENT nesting (one unit per
    /// structure element), so a legitimately deep 40-element tree --
    /// which the old 3-units-per-level counting rejected at ~22 --
    /// redraws cleanly and its old text is detached.
    #[tokio::test]
    async fn redraw_deep_but_accepted_structure_succeeds_n8() {
        let src_bytes = pdf_with_deep_structure(40);
        let src = write_pdf("048deep-src", &src_bytes);
        let (port, _captured, server) = spawn_mock(Scenario::Happy);
        let mut config = config_for(port);
        config.ocr = false;
        let out = temp_path("048deep-out");
        redraw_synthetic(&src, &out, 1, "make it blue", &config)
            .await
            .expect("40-element-deep structure must redraw (cap counts elements)");
        server.join().expect("server thread");
        let out_bytes = std::fs::read(&out).expect("read output");
        for marker in [&b"OLDDEEPINNER"[..], b"OLDDEEPLEVEL"] {
            assert!(
                !out_bytes.windows(marker.len()).any(|w| w == marker),
                "deep old structure text {marker:?} must not survive"
            );
        }
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    /// 0.4.8 N8: a tree deeper than the 64-element cap trips the typed
    /// structure error BEFORE the endpoint is called (the mock is
    /// never served, so its listener is released with a dummy connect).
    #[tokio::test]
    async fn redraw_over_depth_cap_structure_errors_before_endpoint_n8() {
        let src_bytes = pdf_with_deep_structure(80);
        let src = write_pdf("048overdeep-src", &src_bytes);
        let (port, captured, server) = spawn_mock(Scenario::Happy);
        let mut config = config_for(port);
        config.ocr = false;
        let out = temp_path("048overdeep-out");
        let err = redraw_synthetic(&src, &out, 1, "make it blue", &config)
            .await
            .expect_err("structure deeper than the cap must error");
        release_unserved_mock(port);
        server.join().expect("server thread");
        let message = err.to_string();
        assert!(
            message.contains("structure") && message.contains("deeper than 64"),
            "error must name the element-depth cause: {message}"
        );
        assert!(
            lock(&captured).is_empty(),
            "endpoint must not be called when the structure check fails first"
        );
        assert!(!out.exists(), "no output may be written: {message}");
        let _ = std::fs::remove_file(&src);
    }

    /// ParentTree `/Kids` chain of `chain` indirect single-kid nodes
    /// above a leaf holding key 0.
    fn pdf_with_deep_parent_tree_kids(chain: usize) -> Vec<u8> {
        let mut doc = lopdf::Document::load_mem(&razorpdf_core::test_fixtures::draft_status_pdf())
            .expect("load fixture");
        let page_id = doc.get_pages()[&1u32];
        if let Ok(page) = doc.get_dictionary_mut(page_id) {
            page.set("StructParents", Object::Integer(0));
        }
        let mut para = Dictionary::new();
        para.set("Type", Object::Name(b"StructElem".to_vec()));
        para.set("Pg", Object::Reference(page_id));
        para.set("ActualText", string_obj(b"OLDN9PARA"));
        para.set("K", Object::Integer(0));
        let para_id = doc.add_object(Object::Dictionary(para));
        let mut leaf = Dictionary::new();
        leaf.set(
            "Nums",
            Object::Array(vec![
                Object::Integer(0),
                Object::Array(vec![Object::Reference(para_id)]),
            ]),
        );
        let mut prev_id = doc.add_object(Object::Dictionary(leaf));
        for _ in 0..chain {
            let mut node = Dictionary::new();
            node.set("Kids", Object::Array(vec![Object::Reference(prev_id)]));
            prev_id = doc.add_object(Object::Dictionary(node));
        }
        let mut root = Dictionary::new();
        root.set("Type", Object::Name(b"StructTreeRoot".to_vec()));
        root.set("K", Object::Reference(para_id));
        root.set("ParentTree", Object::Reference(prev_id));
        let root_id = doc.add_object(Object::Dictionary(root));
        if let Ok(catalog) = doc.catalog_mut() {
            catalog.set("StructTreeRoot", Object::Reference(root_id));
        }
        let mut buf = Vec::new();
        doc.save_to(&mut buf).expect("serialize fixture");
        buf
    }

    /// 0.4.8 N9: a crafted deep ParentTree `/Kids` chain must return
    /// the typed structure error, not overflow the stack (the walk is
    /// depth-capped and shares the structure budget).
    #[tokio::test]
    async fn redraw_deep_parent_tree_kids_chain_is_typed_error_n9() {
        let src_bytes = pdf_with_deep_parent_tree_kids(200);
        let src = write_pdf("048n9-src", &src_bytes);
        let (port, _captured, server) = spawn_mock(Scenario::Happy);
        let mut config = config_for(port);
        config.ocr = false;
        let out = temp_path("048n9-out");
        let err = redraw_synthetic(&src, &out, 1, "make it blue", &config)
            .await
            .expect_err("deep ParentTree /Kids chain must error, not crash");
        release_unserved_mock(port);
        server.join().expect("server thread");
        let message = err.to_string();
        assert!(
            message.contains("structure"),
            "error must name the structure cause: {message}"
        );
        assert!(!out.exists(), "no output may be written: {message}");
        let _ = std::fs::remove_file(&src);
    }

    /// 0.4.8 P3 fixture: the page's `/StructParents` is an INDIRECT
    /// integer, and the ParentTree is a `/Kids` tree whose leaves
    /// carry `/Limits` (one leaf holds only the redrawn key).
    fn pdf_with_indirect_struct_parents_and_limits() -> Vec<u8> {
        let mut doc = lopdf::Document::load_mem(&razorpdf_core::test_fixtures::draft_status_pdf())
            .expect("load fixture");
        let page_id = doc.get_pages()[&1u32];
        let sp_id = doc.add_object(Object::Integer(0));
        if let Ok(page) = doc.get_dictionary_mut(page_id) {
            page.set("StructParents", Object::Reference(sp_id));
        }
        let mut para = Dictionary::new();
        para.set("Type", Object::Name(b"StructElem".to_vec()));
        para.set("Pg", Object::Reference(page_id));
        para.set("ActualText", string_obj(b"OLDLIMITSPARA"));
        para.set("K", Object::Integer(0));
        let para_id = doc.add_object(Object::Dictionary(para));
        let mut kept = Dictionary::new();
        kept.set("Type", Object::Name(b"StructElem".to_vec()));
        kept.set("ActualText", string_obj(b"KEPTLIMITS"));
        kept.set("K", Object::Integer(7));
        let kept_id = doc.add_object(Object::Dictionary(kept));
        let limits =
            |lo: i64, hi: i64| Object::Array(vec![Object::Integer(lo), Object::Integer(hi)]);
        let mut leaf_a = Dictionary::new();
        leaf_a.set("Limits", limits(0, 0));
        leaf_a.set(
            "Nums",
            Object::Array(vec![
                Object::Integer(0),
                Object::Array(vec![Object::Reference(para_id)]),
            ]),
        );
        let leaf_a_id = doc.add_object(Object::Dictionary(leaf_a));
        let mut leaf_b = Dictionary::new();
        leaf_b.set("Limits", limits(1, 2));
        leaf_b.set(
            "Nums",
            Object::Array(vec![
                Object::Integer(1),
                Object::Array(vec![Object::Reference(kept_id)]),
                Object::Integer(2),
                Object::Array(vec![Object::Reference(kept_id)]),
            ]),
        );
        let leaf_b_id = doc.add_object(Object::Dictionary(leaf_b));
        let mut parent_tree = Dictionary::new();
        parent_tree.set("Limits", limits(0, 2));
        parent_tree.set(
            "Kids",
            Object::Array(vec![
                Object::Reference(leaf_a_id),
                Object::Reference(leaf_b_id),
            ]),
        );
        let parent_tree_id = doc.add_object(Object::Dictionary(parent_tree));
        let mut root = Dictionary::new();
        root.set("Type", Object::Name(b"StructTreeRoot".to_vec()));
        root.set(
            "K",
            Object::Array(vec![Object::Reference(para_id), Object::Reference(kept_id)]),
        );
        root.set("ParentTree", Object::Reference(parent_tree_id));
        let root_id = doc.add_object(Object::Dictionary(root));
        if let Ok(catalog) = doc.catalog_mut() {
            catalog.set("StructTreeRoot", Object::Reference(root_id));
        }
        let mut buf = Vec::new();
        doc.save_to(&mut buf).expect("serialize fixture");
        buf
    }

    /// 0.4.8 P3: an indirect `/StructParents` resolves, so key 0 is
    /// removed; `/Limits` follows removals (root shrinks to [1 2], a
    /// leaf emptied of its only key loses `/Limits` entirely).
    #[tokio::test]
    async fn redraw_resolves_indirect_struct_parents_and_updates_limits() {
        let src_bytes = pdf_with_indirect_struct_parents_and_limits();
        let src = write_pdf("048limits-src", &src_bytes);
        let (port, _captured, server) = spawn_mock(Scenario::Happy);
        let mut config = config_for(port);
        config.ocr = false;
        let out = temp_path("048limits-out");
        redraw_synthetic(&src, &out, 1, "make it blue", &config)
            .await
            .expect("redraw with indirect StructParents");
        server.join().expect("server thread");
        let doc = lopdf::Document::load(&out).expect("load output");
        let parent_tree = output_parent_tree(&doc);
        let kids_arr = match parent_tree.get(b"Kids").expect("kids") {
            Object::Array(items) => items.clone(),
            other => panic!("Kids is {other:?}"),
        };
        assert_eq!(kids_arr.len(), 2, "both leaves stay: {kids_arr:?}");
        let leaf_a = crate::resolve_dict(&doc, &kids_arr[0]).expect("leaf_a");
        assert!(
            nums_keys(&doc, &leaf_a).is_empty(),
            "indirect StructParents key 0 must be removed from leaf_a"
        );
        assert!(
            leaf_a.get(b"Limits").is_err(),
            "emptied leaf must lose /Limits: {leaf_a:?}"
        );
        let leaf_b = crate::resolve_dict(&doc, &kids_arr[1]).expect("leaf_b");
        assert_eq!(
            nums_keys(&doc, &leaf_b),
            vec![1, 2],
            "other keys stay in leaf_b"
        );
        let root_limits = match parent_tree.get(b"Limits").expect("root limits") {
            Object::Array(items) => items
                .iter()
                .map(|item| item.as_i64().expect("limit bound"))
                .collect::<Vec<_>>(),
            other => panic!("Limits is {other:?}"),
        };
        assert_eq!(
            root_limits,
            vec![1, 2],
            "root /Limits must shrink after key 0 removal"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    /// 0.4.9 N11 shape A fixture: an ancestor whose OWN `/Pg` names
    /// the OTHER page while its whole `/K` subtree is on the redrawn
    /// page, next to a mixed ancestor (also `/Pg` other page) whose
    /// subtree spans both pages.
    fn pdf_with_ancestor_pg_other_whole_subtree_redrawn_n11a() -> Vec<u8> {
        let mut doc = lopdf::Document::load_mem(&razorpdf_core::test_fixtures::draft_status_pdf())
            .expect("load fixture");
        let page_id = doc.get_pages()[&1u32];
        if let Ok(page) = doc.get_dictionary_mut(page_id) {
            page.set("StructParents", Object::Integer(0));
        }
        let other_id = other_page_id(&mut doc);
        let mut span_p = Dictionary::new();
        span_p.set("Type", Object::Name(b"StructElem".to_vec()));
        span_p.set("Pg", Object::Reference(page_id));
        span_p.set("ActualText", string_obj(b"N11ASPANPACT"));
        span_p.set("K", Object::Integer(0));
        let span_p_id = doc.add_object(Object::Dictionary(span_p));
        let mut ancestor_q = Dictionary::new();
        ancestor_q.set("Type", Object::Name(b"StructElem".to_vec()));
        ancestor_q.set("Pg", Object::Reference(other_id));
        ancestor_q.set("ActualText", string_obj(b"N11AANCQACT"));
        ancestor_q.set("Alt", string_obj(b"N11AANCQALT"));
        ancestor_q.set("E", string_obj(b"N11AANCQEXP"));
        ancestor_q.set("T", string_obj(b"N11AANCQTIT"));
        ancestor_q.set("K", Object::Array(vec![Object::Reference(span_p_id)]));
        let ancestor_q_id = doc.add_object(Object::Dictionary(ancestor_q));
        let mut span_p2 = Dictionary::new();
        span_p2.set("Type", Object::Name(b"StructElem".to_vec()));
        span_p2.set("Pg", Object::Reference(page_id));
        span_p2.set("K", Object::Integer(1));
        let span_p2_id = doc.add_object(Object::Dictionary(span_p2));
        let mut span_q = Dictionary::new();
        span_q.set("Type", Object::Name(b"StructElem".to_vec()));
        span_q.set("Pg", Object::Reference(other_id));
        span_q.set("ActualText", string_obj(b"N11AKEPTSPANQ"));
        span_q.set("K", Object::Integer(9));
        let span_q_id = doc.add_object(Object::Dictionary(span_q));
        let mut mixed_q = Dictionary::new();
        mixed_q.set("Type", Object::Name(b"StructElem".to_vec()));
        mixed_q.set("Pg", Object::Reference(other_id));
        mixed_q.set("ActualText", string_obj(b"N11AKEPTMIXED"));
        mixed_q.set(
            "K",
            Object::Array(vec![
                Object::Reference(span_p2_id),
                Object::Reference(span_q_id),
            ]),
        );
        let mixed_q_id = doc.add_object(Object::Dictionary(mixed_q));
        let mut parent_tree = Dictionary::new();
        parent_tree.set(
            "Nums",
            Object::Array(vec![
                Object::Integer(0),
                Object::Array(vec![
                    Object::Reference(ancestor_q_id),
                    Object::Reference(mixed_q_id),
                ]),
            ]),
        );
        let parent_tree_id = doc.add_object(Object::Dictionary(parent_tree));
        let mut root = Dictionary::new();
        root.set("Type", Object::Name(b"StructTreeRoot".to_vec()));
        root.set(
            "K",
            Object::Array(vec![
                Object::Reference(ancestor_q_id),
                Object::Reference(mixed_q_id),
            ]),
        );
        root.set("ParentTree", Object::Reference(parent_tree_id));
        let root_id = doc.add_object(Object::Dictionary(root));
        if let Ok(catalog) = doc.catalog_mut() {
            catalog.set("StructTreeRoot", Object::Reference(root_id));
        }
        let mut buf = Vec::new();
        doc.save_to(&mut buf).expect("serialize fixture");
        buf
    }

    /// 0.4.9 N11 shape A (opus-review §2 N11): the strip decision for
    /// an ancestor comes from its SUBTREE, not its own `/Pg`: an
    /// ancestor with `/Pg` naming another page whose whole `/K`
    /// subtree is the redrawn page loses all four text keys (but
    /// keeps `/Pg`, which names the other page), while a mixed
    /// ancestor with the same `/Pg` keeps its text.
    #[tokio::test]
    async fn redraw_ancestor_pg_other_subtree_decides_text_strip_n11a() {
        let src_bytes = pdf_with_ancestor_pg_other_whole_subtree_redrawn_n11a();
        assert!(
            src_bytes
                .windows(b"N11AANCQACT".len())
                .any(|w| w == b"N11AANCQACT"),
            "fixture must carry the ancestor-q ActualText (control)"
        );
        let src = write_pdf("049n11a-src", &src_bytes);
        let (port, _captured, server) = spawn_mock(Scenario::Happy);
        let mut config = config_for(port);
        config.ocr = false;
        let out = temp_path("049n11a-out");
        redraw_synthetic(&src, &out, 1, "make it blue", &config)
            .await
            .expect("redraw");
        server.join().expect("server thread");
        let out_bytes = std::fs::read(&out).expect("read output");
        for marker in [
            &b"N11AANCQACT"[..],
            b"N11AANCQALT",
            b"N11AANCQEXP",
            b"N11AANCQTIT",
            b"N11ASPANPACT",
        ] {
            assert!(
                !out_bytes.windows(marker.len()).any(|w| w == marker),
                "redrawn-subtree structure text {marker:?} must not survive"
            );
        }
        for marker in [&b"N11AKEPTMIXED"[..], b"N11AKEPTSPANQ"] {
            assert!(
                out_bytes.windows(marker.len()).any(|w| w == marker),
                "mixed/other-page structure text {marker:?} must survive"
            );
        }
        let doc = lopdf::Document::load(&out).expect("load output");
        let root_k = root_k_items(&doc);
        assert_eq!(root_k.len(), 2, "both ancestors stay: {root_k:?}");
        let ancestor_q = crate::resolve_dict(&doc, &root_k[0]).expect("ancestor_q");
        for key in [b"ActualText".as_slice(), b"Alt", b"E", b"T"] {
            assert!(
                ancestor_q.get(key).is_err(),
                "ancestor-q must lose /{} when its whole subtree is redrawn: {ancestor_q:?}",
                String::from_utf8_lossy(key)
            );
        }
        assert!(
            ancestor_q.get(b"Pg").is_ok(),
            "ancestor-q /Pg names ANOTHER page and must be kept: {ancestor_q:?}"
        );
        let mixed_q = crate::resolve_dict(&doc, &root_k[1]).expect("mixed_q");
        assert!(
            mixed_q.get(b"ActualText").is_ok() && mixed_q.get(b"Pg").is_ok(),
            "mixed ancestor-q keeps /ActualText and /Pg: {mixed_q:?}"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    /// 0.4.9 N11 shape B fixture: untyped dictionaries (neither
    /// `/Type` nor `/K`, and no `/MCID`, so not MCRs and not struct
    /// elems) carrying text keys, tied to the redrawn page both as a
    /// direct `/K` child of a `/Pg`-tied parent (inherited tie) and
    /// as an indirect object with its own `/Pg` tie; untied direct
    /// and indirect twins under a `/Pg`-other-page parent.
    fn pdf_with_untyped_tied_structure_dicts_n11b() -> Vec<u8> {
        let mut doc = lopdf::Document::load_mem(&razorpdf_core::test_fixtures::draft_status_pdf())
            .expect("load fixture");
        let page_id = doc.get_pages()[&1u32];
        if let Ok(page) = doc.get_dictionary_mut(page_id) {
            page.set("StructParents", Object::Integer(0));
        }
        let other_id = other_page_id(&mut doc);
        let text_keys = |dict: &mut Dictionary, stem: &[u8]| {
            let keyed = |dict: &mut Dictionary, name: &str, suffix: &[u8]| {
                let mut marker = stem.to_vec();
                marker.extend_from_slice(suffix);
                dict.set(name, string_obj(&marker));
            };
            keyed(dict, "ActualText", b"ACT");
            keyed(dict, "Alt", b"ALT");
            keyed(dict, "E", b"EXP");
            keyed(dict, "T", b"TIT");
        };
        let mut direct_tied = Dictionary::new();
        text_keys(&mut direct_tied, b"N11BDIR");
        let mut parent_p1 = Dictionary::new();
        parent_p1.set("Type", Object::Name(b"StructElem".to_vec()));
        parent_p1.set("Pg", Object::Reference(page_id));
        parent_p1.set("K", Object::Array(vec![Object::Dictionary(direct_tied)]));
        let parent_p1_id = doc.add_object(Object::Dictionary(parent_p1));
        let mut indirect_tied = Dictionary::new();
        indirect_tied.set("Pg", Object::Reference(page_id));
        text_keys(&mut indirect_tied, b"N11BIND");
        let indirect_tied_id = doc.add_object(Object::Dictionary(indirect_tied));
        let mut parent_p2 = Dictionary::new();
        parent_p2.set("Type", Object::Name(b"StructElem".to_vec()));
        parent_p2.set("Pg", Object::Reference(page_id));
        parent_p2.set(
            "K",
            Object::Array(vec![Object::Reference(indirect_tied_id)]),
        );
        let parent_p2_id = doc.add_object(Object::Dictionary(parent_p2));
        let mut direct_kept = Dictionary::new();
        text_keys(&mut direct_kept, b"N11BKEPTDIR");
        let mut indirect_kept = Dictionary::new();
        indirect_kept.set("Pg", Object::Reference(other_id));
        text_keys(&mut indirect_kept, b"N11BKEPTIND");
        let indirect_kept_id = doc.add_object(Object::Dictionary(indirect_kept));
        let mut parent_q = Dictionary::new();
        parent_q.set("Type", Object::Name(b"StructElem".to_vec()));
        parent_q.set("Pg", Object::Reference(other_id));
        parent_q.set("ActualText", string_obj(b"N11BKEPTPARENT"));
        parent_q.set(
            "K",
            Object::Array(vec![
                Object::Dictionary(direct_kept),
                Object::Reference(indirect_kept_id),
            ]),
        );
        let parent_q_id = doc.add_object(Object::Dictionary(parent_q));
        let mut parent_tree = Dictionary::new();
        parent_tree.set(
            "Nums",
            Object::Array(vec![
                Object::Integer(0),
                Object::Array(vec![
                    Object::Reference(parent_p1_id),
                    Object::Reference(parent_p2_id),
                    Object::Reference(parent_q_id),
                ]),
            ]),
        );
        let parent_tree_id = doc.add_object(Object::Dictionary(parent_tree));
        let mut root = Dictionary::new();
        root.set("Type", Object::Name(b"StructTreeRoot".to_vec()));
        root.set(
            "K",
            Object::Array(vec![
                Object::Reference(parent_p1_id),
                Object::Reference(parent_p2_id),
                Object::Reference(parent_q_id),
            ]),
        );
        root.set("ParentTree", Object::Reference(parent_tree_id));
        let root_id = doc.add_object(Object::Dictionary(root));
        if let Ok(catalog) = doc.catalog_mut() {
            catalog.set("StructTreeRoot", Object::Reference(root_id));
        }
        let mut buf = Vec::new();
        doc.save_to(&mut buf).expect("serialize fixture");
        buf
    }

    /// 0.4.9 N11 shape B (opus-review §2 N11): a tied element with
    /// neither `/Type` nor `/K` loses ALL FOUR text keys, not only
    /// `/ActualText` — in both the direct-dict and the indirect-object
    /// branch. Untied untyped twins keep every key.
    #[tokio::test]
    async fn redraw_untyped_tied_dicts_lose_all_text_keys_n11b() {
        let src_bytes = pdf_with_untyped_tied_structure_dicts_n11b();
        assert!(
            src_bytes
                .windows(b"N11BDIRALT".len())
                .any(|w| w == b"N11BDIRALT"),
            "fixture must carry the direct untyped /Alt (control)"
        );
        let src = write_pdf("049n11b-src", &src_bytes);
        let (port, _captured, server) = spawn_mock(Scenario::Happy);
        let mut config = config_for(port);
        config.ocr = false;
        let out = temp_path("049n11b-out");
        redraw_synthetic(&src, &out, 1, "make it blue", &config)
            .await
            .expect("redraw");
        server.join().expect("server thread");
        let out_bytes = std::fs::read(&out).expect("read output");
        for marker in [
            &b"N11BDIRACT"[..],
            b"N11BDIRALT",
            b"N11BDIREXP",
            b"N11BDIRTIT",
            b"N11BINDACT",
            b"N11BINDALT",
            b"N11BINDEXP",
            b"N11BINDTIT",
        ] {
            assert!(
                !out_bytes.windows(marker.len()).any(|w| w == marker),
                "tied untyped structure text {marker:?} must not survive"
            );
        }
        for marker in [&b"N11BKEPTDIRALT"[..], b"N11BKEPTINDALT", b"N11BKEPTPARENT"] {
            assert!(
                out_bytes.windows(marker.len()).any(|w| w == marker),
                "untied untyped structure text {marker:?} must survive"
            );
        }
        let doc = lopdf::Document::load(&out).expect("load output");
        let root_k = root_k_items(&doc);
        assert_eq!(root_k.len(), 3, "all three parents stay: {root_k:?}");
        for (index, label) in [(0usize, "direct"), (1usize, "indirect")] {
            let parent = crate::resolve_dict(&doc, &root_k[index]).expect("tied parent");
            let children = elem_k_dicts(&doc, &parent);
            assert_eq!(
                children.len(),
                1,
                "{label} untyped child stays in the tree: {children:?}"
            );
            for key in [b"ActualText".as_slice(), b"Alt", b"E", b"T"] {
                assert!(
                    children[0].get(key).is_err(),
                    "{label} tied untyped dict must lose /{}: {:?}",
                    String::from_utf8_lossy(key),
                    children[0]
                );
            }
        }
        let parent_q = crate::resolve_dict(&doc, &root_k[2]).expect("parent_q");
        let kept = elem_k_dicts(&doc, &parent_q);
        assert_eq!(kept.len(), 2, "both untied untyped twins stay: {kept:?}");
        for child in &kept {
            for key in [b"ActualText".as_slice(), b"Alt", b"E", b"T"] {
                assert!(
                    child.get(key).is_ok(),
                    "untied untyped dict must keep /{}: {child:?}",
                    String::from_utf8_lossy(key)
                );
            }
        }
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    /// 0.4.9 N11 shape C fixture: ParentTree keys 0 and 2 are INDIRECT
    /// integer objects; key 0 is the redrawn page's key, keys 1 and 2
    /// belong to other pages. `/Limits` spans all three.
    fn pdf_with_indirect_parent_tree_keys_n11c() -> Vec<u8> {
        let mut doc = lopdf::Document::load_mem(&razorpdf_core::test_fixtures::draft_status_pdf())
            .expect("load fixture");
        let page_id = doc.get_pages()[&1u32];
        if let Ok(page) = doc.get_dictionary_mut(page_id) {
            page.set("StructParents", Object::Integer(0));
        }
        let mut para = Dictionary::new();
        para.set("Type", Object::Name(b"StructElem".to_vec()));
        para.set("Pg", Object::Reference(page_id));
        para.set("ActualText", string_obj(b"N11COLD"));
        para.set("K", Object::Integer(0));
        let para_id = doc.add_object(Object::Dictionary(para));
        let mut kept = Dictionary::new();
        kept.set("Type", Object::Name(b"StructElem".to_vec()));
        kept.set("ActualText", string_obj(b"N11CKEPT"));
        kept.set("K", Object::Integer(7));
        let kept_id = doc.add_object(Object::Dictionary(kept));
        let key0_id = doc.add_object(Object::Integer(0));
        let key2_id = doc.add_object(Object::Integer(2));
        let mut parent_tree = Dictionary::new();
        parent_tree.set(
            "Limits",
            Object::Array(vec![Object::Integer(0), Object::Integer(2)]),
        );
        parent_tree.set(
            "Nums",
            Object::Array(vec![
                Object::Reference(key0_id),
                Object::Array(vec![Object::Reference(para_id)]),
                Object::Integer(1),
                Object::Array(vec![Object::Reference(kept_id)]),
                Object::Reference(key2_id),
                Object::Array(vec![Object::Reference(kept_id)]),
            ]),
        );
        let parent_tree_id = doc.add_object(Object::Dictionary(parent_tree));
        let mut root = Dictionary::new();
        root.set("Type", Object::Name(b"StructTreeRoot".to_vec()));
        root.set(
            "K",
            Object::Array(vec![Object::Reference(para_id), Object::Reference(kept_id)]),
        );
        root.set("ParentTree", Object::Reference(parent_tree_id));
        let root_id = doc.add_object(Object::Dictionary(root));
        if let Ok(catalog) = doc.catalog_mut() {
            catalog.set("StructTreeRoot", Object::Reference(root_id));
        }
        let mut buf = Vec::new();
        doc.save_to(&mut buf).expect("serialize fixture");
        buf
    }

    /// 0.4.9 N11 shape C (opus-review §2 N11): a ParentTree key stored
    /// as an indirect integer resolves for the scrub — key 0 is
    /// removed, indirect key 2 and direct key 1 stay, and `/Limits`
    /// recomputes from the surviving (resolved) keys.
    #[tokio::test]
    async fn redraw_resolves_indirect_parent_tree_keys_n11c() {
        let src_bytes = pdf_with_indirect_parent_tree_keys_n11c();
        let fixture = lopdf::Document::load_mem(&src_bytes).expect("load fixture");
        let fixture_pt = output_parent_tree(&fixture);
        let fixture_nums = numbers_items(&fixture, fixture_pt.get(b"Nums").expect("nums"))
            .expect("fixture nums array");
        assert!(
            matches!(fixture_nums[0], Object::Reference(_)),
            "fixture control: key 0 must be an indirect integer: {:?}",
            fixture_nums[0]
        );
        assert!(
            src_bytes.windows(b"N11COLD".len()).any(|w| w == b"N11COLD"),
            "fixture must carry the detached paragraph text (control)"
        );
        let src = write_pdf("049n11c-src", &src_bytes);
        let (port, _captured, server) = spawn_mock(Scenario::Happy);
        let mut config = config_for(port);
        config.ocr = false;
        let out = temp_path("049n11c-out");
        redraw_synthetic(&src, &out, 1, "make it blue", &config)
            .await
            .expect("redraw");
        server.join().expect("server thread");
        let out_bytes = std::fs::read(&out).expect("read output");
        assert!(
            !out_bytes.windows(b"N11COLD".len()).any(|w| w == b"N11COLD"),
            "detached paragraph text must not survive"
        );
        assert!(
            out_bytes
                .windows(b"N11CKEPT".len())
                .any(|w| w == b"N11CKEPT"),
            "kept element text must survive"
        );
        let doc = lopdf::Document::load(&out).expect("load output");
        let parent_tree = output_parent_tree(&doc);
        let nums = numbers_items(&doc, parent_tree.get(b"Nums").expect("nums"))
            .expect("output nums array");
        let keys: Vec<i64> = nums
            .iter()
            .step_by(2)
            .map(|item| match item {
                Object::Reference(id) => doc
                    .get_object(*id)
                    .expect("indirect key object")
                    .as_i64()
                    .expect("indirect key integer"),
                other => other.as_i64().expect("direct key integer"),
            })
            .collect();
        assert_eq!(
            keys,
            vec![1, 2],
            "indirect key 0 removed; keys 1 and (indirect) 2 kept"
        );
        let limits: Vec<i64> = match parent_tree.get(b"Limits").expect("limits") {
            Object::Array(items) => items
                .iter()
                .map(|item| item.as_i64().expect("limit bound"))
                .collect(),
            other => panic!("Limits is {other:?}"),
        };
        assert_eq!(
            limits,
            vec![1, 2],
            "/Limits must recompute from the surviving resolved keys"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    /// 0.4.9 N12 fixture: a page rotated by `rotate` degrees with
    /// FreeText, Square and Circle annotations, each carrying
    /// `/Rect [72 700 200 720]` and `/RD [1 2 3 4]`
    /// (`[left top right bottom]` inner margins, ISO 32000-2 Table 180).
    fn pdf_with_rotated_rd_annots(rotate: i64) -> Vec<u8> {
        let mut doc = lopdf::Document::load_mem(&razorpdf_core::test_fixtures::draft_status_pdf())
            .expect("load fixture");
        let page_id = doc.get_pages()[&1u32];
        let nums = |values: &[i64]| -> Object {
            Object::Array(
                values
                    .iter()
                    .map(|v| Object::Integer(*v))
                    .collect::<Vec<_>>(),
            )
        };
        let mut ids = Vec::new();
        for subtype in [b"FreeText".as_slice(), b"Square", b"Circle"] {
            let mut annot = Dictionary::new();
            annot.set("Type", Object::Name(b"Annot".to_vec()));
            annot.set("Subtype", Object::Name(subtype.to_vec()));
            annot.set("Rect", nums(&[72, 700, 200, 720]));
            annot.set("RD", nums(&[1, 2, 3, 4]));
            ids.push(doc.add_object(Object::Dictionary(annot)));
        }
        let page = doc.get_dictionary_mut(page_id).expect("page dict");
        page.set("Rotate", Object::Integer(rotate));
        page.set(
            "Annots",
            Object::Array(ids.iter().map(|id| Object::Reference(*id)).collect()),
        );
        let mut buf = Vec::new();
        doc.save_to(&mut buf).expect("serialize fixture");
        buf
    }

    /// 0.4.9 N12 (opus-review §2 N12), order corrected for 0.4.10
    /// fix D (opus-review §4 N13): rotated `/RD` inner margins
    /// permute with the rotation beside the rotated `/Rect`.
    /// `/RD` is `[left top right bottom]` per ISO 32000-2
    /// Table 180 (see [`transformed_rd`]); a clockwise quarter
    /// turn sends old bottom->left, right->bottom, top->right and
    /// left->top, so `[l t r b]` becomes `[b l t r]` (90°),
    /// `[r b l t]` (180°, unchanged from the pre-fix code) or
    /// `[t r b l]` (270°), and 0° is the identity. `/Rect` is
    /// asserted too, proving the rotation really was applied.
    #[tokio::test]
    async fn redraw_rotated_rd_permuted_with_rotation_n12() {
        let cases: [(i64, [f64; 4], [f64; 4]); 4] = [
            (0, [72.0, 700.0, 200.0, 720.0], [1.0, 2.0, 3.0, 4.0]),
            (90, [700.0, 412.0, 720.0, 540.0], [4.0, 1.0, 2.0, 3.0]),
            (180, [412.0, 72.0, 540.0, 92.0], [3.0, 4.0, 1.0, 2.0]),
            (270, [72.0, 72.0, 92.0, 200.0], [2.0, 3.0, 4.0, 1.0]),
        ];
        for (rotate, expected_rect, expected_rd) in cases {
            let src_bytes = pdf_with_rotated_rd_annots(rotate);
            let tag = format!("049n12-{rotate}");
            let src = write_pdf(&format!("{tag}-src"), &src_bytes);
            let (port, _captured, server) = spawn_mock(Scenario::Happy);
            let mut config = config_for(port);
            config.ocr = false;
            let out = temp_path(&format!("{tag}-out"));
            redraw_synthetic(&src, &out, 1, "make it blue", &config)
                .await
                .expect("redraw rotated");
            server.join().expect("server thread");
            let doc = lopdf::Document::load(&out).expect("load output");
            let page_id = doc.get_pages()[&1u32];
            let annots = annots_of(&doc, page_id);
            for subtype in [b"FreeText".as_slice(), b"Square", b"Circle"] {
                let annot = annot_by_subtype(&annots, subtype);
                let subtype_label = String::from_utf8_lossy(subtype);
                assert_eq!(
                    annot_numbers(&doc, annot, b"Rect"),
                    expected_rect,
                    "{subtype_label} /Rect must rotate {rotate} degrees (control)"
                );
                assert_eq!(
                    annot_numbers(&doc, annot, b"RD"),
                    expected_rd,
                    "{subtype_label} /RD margins must permute {rotate} degrees"
                );
            }
            let _ = std::fs::remove_file(&src);
            let _ = std::fs::remove_file(&out);
        }
    }

    /// 0.4.9 depth boundary (opus-review §4): the element-depth cap
    /// is exactly 64 — a 64-element-deep tree redraws and detaches
    /// cleanly, a 65-element-deep tree fails with the typed structure
    /// error before the endpoint is called.
    #[tokio::test]
    async fn redraw_structure_depth_boundary_64_passes_65_errors() {
        let src_bytes = pdf_with_deep_structure(64);
        let src = write_pdf("049depth64-src", &src_bytes);
        let (port, _captured, server) = spawn_mock(Scenario::Happy);
        let mut config = config_for(port);
        config.ocr = false;
        let out = temp_path("049depth64-out");
        redraw_synthetic(&src, &out, 1, "make it blue", &config)
            .await
            .expect("64-element-deep structure must redraw (cap boundary)");
        server.join().expect("server thread");
        let out_bytes = std::fs::read(&out).expect("read output");
        for marker in [&b"OLDDEEPINNER"[..], b"OLDDEEPLEVEL"] {
            assert!(
                !out_bytes.windows(marker.len()).any(|w| w == marker),
                "deep old structure text {marker:?} must not survive at depth 64"
            );
        }
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);

        let src_bytes = pdf_with_deep_structure(65);
        let src = write_pdf("049depth65-src", &src_bytes);
        let (port, captured, server) = spawn_mock(Scenario::Happy);
        let mut config = config_for(port);
        config.ocr = false;
        let out = temp_path("049depth65-out");
        let err = redraw_synthetic(&src, &out, 1, "make it blue", &config)
            .await
            .expect_err("65-element-deep structure must error at the cap");
        release_unserved_mock(port);
        server.join().expect("server thread");
        let message = err.to_string();
        assert!(
            message.contains("structure") && message.contains("deeper than 64"),
            "error must name the element-depth cause: {message}"
        );
        assert!(
            lock(&captured).is_empty(),
            "endpoint must not be called for the 65-deep tree"
        );
        assert!(!out.exists(), "no output may be written: {message}");
        let _ = std::fs::remove_file(&src);
    }
}
