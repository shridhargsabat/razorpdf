//! VLM page redraw: render a page, ask an image-capable
//! OpenAI-compatible endpoint to redraw it, replace the page with the
//! returned image, and (when tesseract is on PATH) re-hydrate an
//! invisible OCR text layer.
//!
//! Experimental and off by default: `config.image_response` must be
//! explicitly true (the endpoint is declared image-capable), otherwise
//! a typed error names that requirement instead of silently calling a
//! text-only endpoint. The input file is never modified.

use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use base64::Engine as _;
use lopdf::{Dictionary, Object};
use serde::Serialize;

use crate::{
    add_page_resource, add_stream_object, escape_pdf_literal, fmt_num, load, page_box, save,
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
    /// Tesseract binary path/name (`tesseract` by default). Overridable
    /// mainly so tests can point at a missing binary deterministically.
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
            tesseract_path: "tesseract".to_string(),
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

/// Redraw `page` (1-based) in `input` per `instruction`, writing `out`.
///
/// Renders the page (core canvas: `pdftoppm` when present, else the
/// synthetic canvas), sends image + instruction to the configured
/// image-response endpoint via core's [`HttpVlmProvider`]
/// (`complete_image_edit`), replaces the page content with the returned
/// image scaled to the page box, and draws an invisible OCR text layer
/// when `config.ocr` and tesseract is available. Failures at the
/// endpoint, in decoding its response, or for a non-image response are
/// [`EditError::Redraw`] naming the cause; no output is written then.
pub async fn redraw_page(
    input: &Path,
    out: &Path,
    page: usize,
    instruction: &str,
    config: &RedrawConfig,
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

    // Render the page to PNG (pdftoppm via core's Auto canvas, with the
    // synthetic canvas as its built-in fallback).
    let pages = razorpdf_core::extractor::extract_document(&bytes, &input.to_string_lossy())
        .map_err(|e| EditError::Extract {
            path: input.to_path_buf(),
            reason: e.to_string(),
        })?;
    let page_elements = pages.get(page - 1).ok_or_else(|| EditError::Redraw {
        path: input.to_path_buf(),
        reason: format!("page {page} missing from extraction"),
    })?;
    let canvas = razorpdf_core::vlm::cropper::render_page_canvas(
        &bytes,
        page_elements,
        dpi,
        razorpdf_core::vlm::cropper::CanvasSource::Auto,
    );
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

    // OCR (best effort): outcome is reported, never fatal.
    let (ocr_status, ocr_detail, words) = if !config.ocr {
        (
            "disabled".to_string(),
            Some("ocr disabled in config (--no-ocr)".to_string()),
            Vec::new(),
        )
    } else {
        match ocr_page(&png, &config.tesseract_path, dpi, &page_box) {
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

    let (box_w, box_h) = (page_box[2] - page_box[0], page_box[3] - page_box[1]);
    let mut content = format!(
        "q {} 0 0 {} {} {} cm /{} Do Q\n",
        fmt_num(box_w),
        fmt_num(box_h),
        fmt_num(page_box[0]),
        fmt_num(page_box[1]),
        String::from_utf8_lossy(REDRAW_IMAGE_NAME),
    )
    .into_bytes();
    if !words.is_empty() {
        content.extend_from_slice(&ocr_content(&words));
    }

    add_page_resource(
        &mut doc,
        page_id,
        "XObject",
        REDRAW_IMAGE_NAME,
        Object::Reference(img_id),
    );
    if !words.is_empty() {
        let mut font_dict = Dictionary::new();
        font_dict.set("Type", Object::Name(b"Font".to_vec()));
        font_dict.set("Subtype", Object::Name(b"Type1".to_vec()));
        font_dict.set("BaseFont", Object::Name(b"Helvetica".to_vec()));
        font_dict.set("Encoding", Object::Name(b"WinAnsiEncoding".to_vec()));
        let font_id = doc.add_object(Object::Dictionary(font_dict));
        add_page_resource(
            &mut doc,
            page_id,
            "Font",
            OCR_FONT_NAME,
            Object::Reference(font_id),
        );
    }
    let content_id = add_stream_object(&mut doc, Dictionary::new(), content);
    if let Ok(dict) = doc.get_dictionary_mut(page_id) {
        dict.set("Contents", Object::Reference(content_id));
    }
    // The old page content/fonts are now unreachable; prune them so the
    // output does not carry the replaced page twice.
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

/// Run tesseract TSV OCR over `png`; `Err(reason)` is a reportable skip.
fn ocr_page(
    png: &[u8],
    tesseract: &str,
    dpi: u32,
    page_box: &[f64; 4],
) -> Result<Vec<OcrWord>, String> {
    let tag = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "razorpdf-redraw-ocr-{}-{tag}.png",
        std::process::id()
    ));
    let write_result = std::fs::write(&path, png);
    if let Err(e) = write_result {
        return Err(format!("cannot spill page PNG for OCR: {e}"));
    }
    let result = run_tesseract(tesseract, &path, dpi, page_box);
    let _ = std::fs::remove_file(&path);
    result
}

fn run_tesseract(
    tesseract: &str,
    png_path: &Path,
    dpi: u32,
    page_box: &[f64; 4],
) -> Result<Vec<OcrWord>, String> {
    let output = std::process::Command::new(tesseract)
        .arg(png_path)
        .arg("stdout")
        .arg("tsv")
        .output();
    let output = match output {
        Ok(output) => output,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(format!(
                "tesseract not found on PATH (tried '{tesseract}'); \
                 page replaced with image only"
            ));
        }
        Err(e) => return Err(format!("tesseract failed to run: {e}")),
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let clipped: String = stderr.chars().take(200).collect();
        return Err(format!(
            "tesseract exited with {}: {clipped}",
            output.status
        ));
    }
    if output.stdout.len() > MAX_OCR_OUTPUT_BYTES {
        return Err("tesseract output exceeds size budget; OCR skipped".to_string());
    }
    let text = String::from_utf8_lossy(&output.stdout);
    Ok(parse_tsv(&text, dpi, page_box))
}

/// Parse tesseract TSV (word level 5 only) into PDF-point words.
fn parse_tsv(tsv: &str, dpi: u32, page_box: &[f64; 4]) -> Vec<OcrWord> {
    let scale = 72.0 / f64::from(dpi.max(1));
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
        let size = (height * scale * 0.9).max(1.0);
        words.push(OcrWord {
            x: page_box[0] + left * scale,
            baseline_y: page_box[3] - (top + height) * scale + size * 0.2,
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
        let report = redraw_page(&src, &out, 1, "make it blue", &config)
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
        let err = redraw_page(&src, &out, 1, "make it blue", &config_for(port))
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
        let err = redraw_page(&src, &out, 1, "make it blue", &config_for(port))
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
        let err = redraw_page(&src, &out, 1, "make it blue", &config_for(port))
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
        let err = redraw_page(&src, &out, 1, "make it blue", &config_for(port))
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
        let err = redraw_page(&src, &out, 1, "make it blue", &config)
            .await
            .expect_err("capability gate");
        assert!(matches!(err, EditError::InvalidRedraw { .. }), "{err:?}");
        assert!(err.to_string().contains("image_response"), "{err}");

        let (port, _captured, server) = spawn_mock(Scenario::Happy);
        let mut config = config_for(port);
        config.ocr = false;
        let report = redraw_page(&src, &out, 1, "make it blue", &config)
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
        let err = redraw_page(&src, &out, 9, "make it blue", &config)
            .await
            .expect_err("page out of range");
        assert!(err.to_string().contains('9'), "{err}");
        let err = redraw_page(&src, &out, 1, "  ", &config)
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
        let words = parse_tsv(tsv, 150, &[0.0, 0.0, 612.0, 792.0]);
        assert_eq!(words.len(), 1, "{words:?}");
        assert_eq!(words[0].text, "Hello");
        // 150px at 150dpi = 72pt.
        assert!((words[0].x - 72.0).abs() < 0.01, "{words:?}");
    }
}
