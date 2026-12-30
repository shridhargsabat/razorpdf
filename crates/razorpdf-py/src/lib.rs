//! PyO3 Python bindings: `parse_file` and `to_markdown`.
//!
//! Rust parsing runs on a shared tokio runtime with the GIL released
//! (`detach`), so concurrent Python threads parse in parallel.

// `#[pyfunction]`-generated wrappers trip clippy::useless_conversion on
// `PyResult`; the lint cannot see into the macro expansion, so allow
// crate-wide (this crate is nothing but pyfunction shims).
#![allow(clippy::useless_conversion)]

use std::sync::{Arc, OnceLock};

use pyo3::exceptions::{PyRuntimeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::PyDict;
use razorpdf_core::{
    assembler,
    emitter::{self},
    extractor::extract_with_schema as core_extract_schema,
    vlm::{cropper::CanvasSource, HttpVlmProvider, NoVlmProvider, TesseractProvider},
    BBox, OcrMode, ParsedDocument, ParserConfig,
};

/// One BM25 hit, serialized to a Python dict via `pythonize`.
#[derive(serde::Serialize)]
struct ChunkHit<'a> {
    chunk_id: &'a str,
    page: usize,
    bbox: &'a BBox,
    section_path: &'a [String],
    score: f32,
    markdown: &'a str,
}

/// Parse the `canvas_source` keyword (`None`/`"synthetic"`/`"auto"`).
fn parse_canvas_source(canvas_source: Option<&str>) -> PyResult<Option<CanvasSource>> {
    match canvas_source {
        None | Some("synthetic") => Ok(None),
        Some("auto") => Ok(Some(CanvasSource::Auto)),
        Some(other) => Err(PyValueError::new_err(format!(
            "canvas_source must be 'synthetic' or 'auto', got '{other}'"
        ))),
    }
}

/// Parse the `ocr` keyword (`None` → `RAZORPDF_OCR` env → none).
fn parse_ocr(ocr: Option<&str>) -> PyResult<OcrMode> {
    OcrMode::resolve(ocr).map_err(PyValueError::new_err)
}

/// Shared tokio runtime for blocking on the async assembler.
fn runtime() -> Result<&'static tokio::runtime::Runtime, String> {
    static RT: OnceLock<Result<tokio::runtime::Runtime, String>> = OnceLock::new();
    RT.get_or_init(|| tokio::runtime::Runtime::new().map_err(|e| format!("tokio runtime: {e}")))
        .as_ref()
        .map_err(|e| e.clone())
}

/// Assemble a document synchronously (no Python types touched: safe to call
/// without the GIL). An explicit `Some(ocr)` wins; `None` resolves
/// `RAZORPDF_OCR` fallibly here (not via [`ParserConfig::default`], which
/// silently falls back to `None`), so every entry point sharing this helper
/// errors on an invalid env value instead of ignoring it.
fn assemble_sync(
    path: &str,
    vlm_url: Option<&str>,
    canvas_source: Option<CanvasSource>,
    stitch_pages: bool,
    use_cache: bool,
    ocr: Option<OcrMode>,
) -> Result<ParsedDocument, String> {
    let runtime = runtime()?;
    runtime.block_on(async {
        let resolved_ocr = match ocr {
            Some(mode) => mode,
            None => OcrMode::resolve(None)?,
        };
        let mut config = ParserConfig {
            enable_cross_page_stitching: stitch_pages,
            ..ParserConfig::default()
        };
        config.vlm.enable_vlm_cache = use_cache;
        config.vlm.ocr = resolved_ocr;
        if let Some(url) = vlm_url {
            config.vlm.url = Some(url.to_string());
        }
        if let Some(canvas) = canvas_source {
            config.vlm.canvas_source = canvas;
        }
        let bytes = std::fs::read(path).map_err(|e| format!("read {path}: {e}"))?;
        if config.vlm.ocr.is_tesseract() {
            // Offline OCR wins over vlm_url when both are given.
            assembler::assemble_document(
                &bytes,
                path,
                &config,
                Arc::new(TesseractProvider::from_config(&config.vlm)),
            )
            .await
            .map_err(|e| e.to_string())
        } else if config.vlm.url.is_some() || std::env::var("RAZORPDF_VLM_URL").is_ok() {
            let http = HttpVlmProvider::new(config.vlm.clone()).map_err(|e| e.to_string())?;
            assembler::assemble_document(&bytes, path, &config, Arc::new(http))
                .await
                .map_err(|e| e.to_string())
        } else {
            assembler::assemble_document(&bytes, path, &config, Arc::new(NoVlmProvider))
                .await
                .map_err(|e| e.to_string())
        }
    })
}

/// Parse a PDF file into a grounded document dict.
///
/// Keys: `source_path`, `total_pages`, `fast_path_pages`,
/// `vlm_fallback_regions`, `elapsed_ms`, `markdown`, `chunks` (each with
/// `chunk_id`, `page_index`, `bbox`, `breadcrumb`, `markdown`,
/// `token_estimate`, `parsed_by_vlm`).
#[pyfunction]
#[pyo3(signature = (path, vlm_url=None, canvas_source=None, stitch_pages=true, use_cache=true, ocr=None))]
fn parse_file(
    py: Python<'_>,
    path: &str,
    vlm_url: Option<&str>,
    canvas_source: Option<&str>,
    stitch_pages: bool,
    use_cache: bool,
    ocr: Option<&str>,
) -> PyResult<Py<PyAny>> {
    let path = path.to_string();
    let vlm_url = vlm_url.map(str::to_string);
    let canvas = parse_canvas_source(canvas_source)?;
    let ocr_mode = parse_ocr(ocr)?;
    let doc = py
        .detach(|| {
            assemble_sync(
                &path,
                vlm_url.as_deref(),
                canvas,
                stitch_pages,
                use_cache,
                Some(ocr_mode),
            )
        })
        .map_err(PyRuntimeError::new_err)?;
    Ok(pythonize::pythonize(py, &doc)?.unbind())
}

/// Convert a PDF file to Markdown.
#[pyfunction]
#[pyo3(signature = (path, stitch_pages=true, use_cache=true))]
fn to_markdown(
    py: Python<'_>,
    path: &str,
    stitch_pages: bool,
    use_cache: bool,
) -> PyResult<String> {
    let path = path.to_string();
    // `to_markdown` has no `ocr` keyword, so resolve `RAZORPDF_OCR`
    // here: an invalid value must error (naming 'tesseract' / 'none')
    // instead of silently falling back via `VlmConfig::default`.
    let ocr_mode = parse_ocr(None)?;
    let doc = py
        .detach(|| assemble_sync(&path, None, None, stitch_pages, use_cache, Some(ocr_mode)))
        .map_err(PyRuntimeError::new_err)?;
    Ok(doc.markdown)
}

/// BM25 + phrase-match retrieval over a PDF's grounded chunks.
///
/// Returns a list of `{chunk_id, page, bbox, section_path, score,
/// markdown}` dicts, best first. `page` is 1-based.
#[pyfunction]
#[pyo3(signature = (path, query, top_k=5))]
fn search_chunks(py: Python<'_>, path: &str, query: &str, top_k: usize) -> PyResult<Py<PyAny>> {
    if query.trim().is_empty() {
        return Err(PyValueError::new_err("query must not be empty"));
    }
    let path = path.to_string();
    let query = query.to_string();
    let (chunks, ranked) = py
        .detach(|| {
            let doc = assemble_sync(&path, None, None, true, true, None)?;
            let ranked = razorpdf_core::search::bm25_rank(&doc.chunks, &query, top_k.max(1));
            Ok::<_, String>((doc.chunks, ranked))
        })
        .map_err(PyRuntimeError::new_err)?;
    let hits: Vec<ChunkHit> = ranked
        .into_iter()
        .map(|(i, score)| {
            let chunk = &chunks[i];
            ChunkHit {
                chunk_id: &chunk.chunk_id,
                page: chunk.page_index + 1,
                bbox: &chunk.bbox,
                section_path: &chunk.breadcrumb,
                score,
                markdown: &chunk.markdown,
            }
        })
        .collect();
    Ok(pythonize::pythonize(py, &hits)?.unbind())
}

/// Render a highlighted citation crop of a page region as WebP bytes.
///
/// `page` is 1-based; `bbox` is `[x0, y0, x1, y1]` in PDF points.
#[pyfunction]
#[pyo3(signature = (path, page, bbox, canvas_source=None))]
fn render_citation(
    py: Python<'_>,
    path: &str,
    page: u32,
    bbox: Vec<f32>,
    canvas_source: Option<&str>,
) -> PyResult<Vec<u8>> {
    if page < 1 {
        return Err(PyValueError::new_err("page is 1-based"));
    }
    if bbox.len() != 4 {
        return Err(PyValueError::new_err("bbox must be [x0, y0, x1, y1]"));
    }
    let (x0, y0, x1, y1) = (bbox[0], bbox[1], bbox[2], bbox[3]);
    if !(x0 < x1 && y0 < y1) {
        return Err(PyValueError::new_err(
            "bbox must satisfy x0 < x1 and y0 < y1",
        ));
    }
    let canvas = parse_canvas_source(canvas_source)?;
    let path = path.to_string();
    py.detach(|| render_citation_sync(&path, page, BBox::new(x0, y0, x1, y1), canvas))
        .map_err(PyRuntimeError::new_err)
}

/// Render path shared by `render_citation` (no Python types: GIL-free).
fn render_citation_sync(
    path: &str,
    page_1based: u32,
    bbox: BBox,
    canvas_source: Option<CanvasSource>,
) -> Result<Vec<u8>, String> {
    use razorpdf_core::{extractor, vlm::cropper};
    let bytes = std::fs::read(path).map_err(|e| format!("read {path}: {e}"))?;
    let pages = extractor::extract_document(&bytes, path).map_err(|e| e.to_string())?;
    let page_data = pages
        .get(page_1based as usize - 1)
        .ok_or_else(|| format!("page {page_1based} out of range (1..={})", pages.len()))?;
    let canvas = cropper::render_page_canvas(
        &bytes,
        page_data,
        150,
        canvas_source.unwrap_or(CanvasSource::Synthetic),
    );
    cropper::render_citation_overlay(&canvas, page_data.width, page_data.height, &bbox, 20.0, 80)
        .map_err(|e| e.to_string())
}

/// Extract structured JSON matching a JSON Schema document.
///
/// `schema_json` is a JSON object string with `properties` (and optional
/// `required`). Returns `{data, provenance, overall_confidence}`.
#[pyfunction]
#[pyo3(signature = (path, schema_json))]
fn extract_schema(py: Python<'_>, path: &str, schema_json: &str) -> PyResult<Py<PyAny>> {
    let schema: serde_json::Value = serde_json::from_str(schema_json)
        .map_err(|e| PyValueError::new_err(format!("schema_json: {e}")))?;
    let path = path.to_string();
    let result = py
        .detach(|| {
            let doc = assemble_sync(&path, None, None, true, true, None)?;
            core_extract_schema(&doc, &schema).map_err(|e| e.to_string())
        })
        .map_err(PyRuntimeError::new_err)?;
    Ok(pythonize::pythonize(py, &result)?.unbind())
}

/// Compare two PDF revisions block-by-block.
///
/// Returns the structured diff (`blocks`, `unchanged`, `modified`,
/// `added`, `removed`) plus a `markdown_diff` redline summary.
#[pyfunction]
#[pyo3(signature = (old_path, new_path))]
fn diff_pdfs(py: Python<'_>, old_path: &str, new_path: &str) -> PyResult<Py<PyAny>> {
    let old_path = old_path.to_string();
    let new_path = new_path.to_string();
    let (diff, markdown_diff) = py
        .detach(|| {
            let old_doc = assemble_sync(&old_path, None, None, true, true, None)?;
            let new_doc = assemble_sync(&new_path, None, None, true, true, None)?;
            let diff = emitter::diff_documents(&old_doc, &new_doc);
            let markdown_diff = emitter::to_markdown_diff(&diff);
            Ok::<_, String>((diff, markdown_diff))
        })
        .map_err(PyRuntimeError::new_err)?;
    let mut value = serde_json::to_value(&diff)
        .map_err(|e| PyRuntimeError::new_err(format!("encode diff: {e}")))?;
    value["markdown_diff"] = serde_json::Value::String(markdown_diff);
    Ok(pythonize::pythonize(py, &value)?.unbind())
}

/// Export chunks as a columnar dict of lists (`chunk_id`, `page`,
/// `bbox_x0`, …, `text`) for `polars.from_dict` / `pyarrow.Table`.
#[pyfunction]
#[pyo3(signature = (path,))]
fn to_columnar_dict(py: Python<'_>, path: &str) -> PyResult<Py<PyAny>> {
    let path = path.to_string();
    let batch = py
        .detach(|| {
            let doc = assemble_sync(&path, None, None, true, true, None)?;
            Ok::<_, String>(emitter::chunks_to_columnar_batch(&doc.chunks))
        })
        .map_err(PyRuntimeError::new_err)?;
    Ok(pythonize::pythonize(py, &batch)?.unbind())
}

/// Render grounded chunks as newline-delimited JSON.
#[pyfunction]
#[pyo3(signature = (path,))]
fn to_jsonl(py: Python<'_>, path: &str) -> PyResult<String> {
    let path = path.to_string();
    py.detach(|| {
        let doc = assemble_sync(&path, None, None, true, true, None)?;
        emitter::chunks_to_jsonl(&doc.chunks).map_err(|e| e.to_string())
    })
    .map_err(PyRuntimeError::new_err)
}

/// Merge PDFs in order into one output file.
///
/// `paths` are input PDFs in merge order; `bookmarks=True` adds one outline
/// entry per input. Returns `{output, page_count, input_page_counts,
/// bookmarks}`.
#[pyfunction]
#[pyo3(signature = (paths, output, bookmarks=false))]
fn merge(py: Python<'_>, paths: Vec<String>, output: &str, bookmarks: bool) -> PyResult<Py<PyAny>> {
    let inputs: Vec<std::path::PathBuf> = paths.iter().map(std::path::PathBuf::from).collect();
    let output = output.to_string();
    let report = py
        .detach(|| {
            razorpdf_edit::merge(&inputs, std::path::Path::new(&output), bookmarks)
                .map_err(|e| e.to_string())
        })
        .map_err(PyRuntimeError::new_err)?;
    Ok(pythonize::pythonize(py, &report)?.unbind())
}

/// Extract 1-based page ranges from a PDF into an output file.
///
/// `ranges` uses 1-based syntax such as `"1-3,7,9-"`; `rotate` optionally
/// rotates kept pages by 90, 180 or 270 degrees. Returns `{output,
/// page_count, pages}`.
#[pyfunction]
#[pyo3(signature = (path, ranges, output, rotate=None))]
fn split(
    py: Python<'_>,
    path: &str,
    ranges: &str,
    output: &str,
    rotate: Option<i32>,
) -> PyResult<Py<PyAny>> {
    let (path, ranges, output) = (path.to_string(), ranges.to_string(), output.to_string());
    let report = py
        .detach(|| {
            razorpdf_edit::split(
                std::path::Path::new(&path),
                &ranges,
                std::path::Path::new(&output),
                rotate,
            )
            .map_err(|e| e.to_string())
        })
        .map_err(PyRuntimeError::new_err)?;
    Ok(pythonize::pythonize(py, &report)?.unbind())
}

/// Rotate pages by 90, 180 or 270 degrees into an output file.
///
/// Rotation is added to any existing `/Rotate` modulo 360. `pages` is a
/// 1-based range spec such as `"1-3,7"` (default: all pages). Returns
/// `{output, page_count, pages, degrees}`.
#[pyfunction]
#[pyo3(signature = (path, output, degrees=90, pages=None))]
fn rotate(
    py: Python<'_>,
    path: &str,
    output: &str,
    degrees: i32,
    pages: Option<&str>,
) -> PyResult<Py<PyAny>> {
    let (path, output, pages) = (
        path.to_string(),
        output.to_string(),
        pages.map(str::to_string),
    );
    let report = py
        .detach(|| {
            razorpdf_edit::rotate(
                std::path::Path::new(&path),
                pages.as_deref(),
                degrees,
                std::path::Path::new(&output),
            )
            .map_err(|e| e.to_string())
        })
        .map_err(PyRuntimeError::new_err)?;
    Ok(pythonize::pythonize(py, &report)?.unbind())
}

/// AES-256 encrypt a PDF into an output file.
///
/// `owner_password` defaults to `user_password`. Passwords are never echoed
/// in results or errors. Returns `{output}`.
#[pyfunction]
#[pyo3(signature = (path, output, user_password, owner_password=None))]
fn encrypt(
    py: Python<'_>,
    path: &str,
    output: &str,
    user_password: &str,
    owner_password: Option<&str>,
) -> PyResult<Py<PyAny>> {
    let (path, output, user_password, owner_password) = (
        path.to_string(),
        output.to_string(),
        user_password.to_string(),
        owner_password.map(str::to_string),
    );
    py.detach(|| {
        razorpdf_edit::encrypt(
            std::path::Path::new(&path),
            std::path::Path::new(&output),
            &user_password,
            owner_password.as_deref().unwrap_or(&user_password),
        )
        .map_err(|e| e.to_string())
    })
    .map_err(PyRuntimeError::new_err)?;
    let value = serde_json::json!({"output": output});
    Ok(pythonize::pythonize(py, &value)?.unbind())
}

/// Decrypt an encrypted PDF into an output file.
///
/// A wrong password raises (it is never echoed). Returns `{output}`.
#[pyfunction]
#[pyo3(signature = (path, output, password))]
fn decrypt(py: Python<'_>, path: &str, output: &str, password: &str) -> PyResult<Py<PyAny>> {
    let (path, output, password) = (path.to_string(), output.to_string(), password.to_string());
    py.detach(|| {
        razorpdf_edit::decrypt(
            std::path::Path::new(&path),
            std::path::Path::new(&output),
            &password,
        )
        .map_err(|e| e.to_string())
    })
    .map_err(PyRuntimeError::new_err)?;
    let value = serde_json::json!({"output": output});
    Ok(pythonize::pythonize(py, &value)?.unbind())
}

/// Stamp text or an image onto PDF pages.
///
/// Exactly one of `text` or `image` (a PNG/JPEG path) is required.
/// Coordinates are PDF points (origin bottom-left). `page` is a 1-based
/// range spec such as `"1-3,7"` (default: all pages); `color` is an
/// `(r, g, b)` tuple of floats in 0..=1. Returns `{output, page_count,
/// pages}`.
#[pyfunction]
#[pyo3(signature = (
    path, output, text=None, image=None, page=None, x=72.0, y=72.0,
    font_size=24.0, rotation=0.0, opacity=1.0, color=None, font="Helvetica",
    width=200.0, height=100.0
))]
#[allow(clippy::too_many_arguments)]
fn stamp(
    py: Python<'_>,
    path: &str,
    output: &str,
    text: Option<&str>,
    image: Option<&str>,
    page: Option<&str>,
    x: f64,
    y: f64,
    font_size: f64,
    rotation: f64,
    opacity: f64,
    color: Option<(f32, f32, f32)>,
    font: &str,
    width: f64,
    height: f64,
) -> PyResult<Py<PyAny>> {
    let (path, output, text, image, page, font) = (
        path.to_string(),
        output.to_string(),
        text.map(str::to_string),
        image.map(str::to_string),
        page.map(str::to_string),
        font.to_string(),
    );
    let report = py
        .detach(|| {
            let input = std::path::Path::new(&path);
            let out = std::path::Path::new(&output);
            match (&text, &image) {
                (Some(text), None) => {
                    let (r, g, b) = color.unwrap_or((0.0, 0.0, 0.0));
                    razorpdf_edit::stamp_text(
                        input,
                        out,
                        page.as_deref(),
                        text,
                        x,
                        y,
                        font_size,
                        rotation,
                        opacity,
                        [r, g, b],
                        &font,
                    )
                    .map_err(|e| e.to_string())
                }
                (None, Some(image)) => razorpdf_edit::stamp_image(
                    input,
                    out,
                    page.as_deref(),
                    std::path::Path::new(image),
                    x,
                    y,
                    width,
                    height,
                    opacity,
                )
                .map_err(|e| e.to_string()),
                (Some(_), Some(_)) => {
                    Err("exactly one of text or image is required, not both".to_string())
                }
                (None, None) => Err("exactly one of text or image is required".to_string()),
            }
        })
        .map_err(PyRuntimeError::new_err)?;
    Ok(pythonize::pythonize(py, &report)?.unbind())
}

/// Overlay (or underlay) a one-page stamp PDF on every page.
///
/// The stamp page is scaled to each page's `/MediaBox`. Returns
/// `{output, page_count, stamp_pdf, under}`.
#[pyfunction]
#[pyo3(signature = (path, output, stamp_pdf, under=false))]
fn watermark(
    py: Python<'_>,
    path: &str,
    output: &str,
    stamp_pdf: &str,
    under: bool,
) -> PyResult<Py<PyAny>> {
    let (path, output, stamp_pdf) = (path.to_string(), output.to_string(), stamp_pdf.to_string());
    let report = py
        .detach(|| {
            razorpdf_edit::watermark(
                std::path::Path::new(&path),
                std::path::Path::new(&output),
                std::path::Path::new(&stamp_pdf),
                under,
            )
            .map_err(|e| e.to_string())
        })
        .map_err(PyRuntimeError::new_err)?;
    Ok(pythonize::pythonize(py, &report)?.unbind())
}

/// List AcroForm fields of a PDF.
///
/// Returns a list of `{name, type, value, page, bbox}` dicts (`value`,
/// `page`, and `bbox` are `None` when absent).
#[pyfunction]
#[pyo3(signature = (path,))]
fn form_fields(py: Python<'_>, path: &str) -> PyResult<Py<PyAny>> {
    let path = path.to_string();
    let fields = py
        .detach(|| {
            razorpdf_edit::list_fields(std::path::Path::new(&path)).map_err(|e| e.to_string())
        })
        .map_err(PyRuntimeError::new_err)?;
    Ok(pythonize::pythonize(py, &fields)?.unbind())
}

/// Fill AcroForm fields by name, optionally flattening widgets.
///
/// `values` maps field names to strings or booleans. Unknown names
/// raise rather than being ignored. With `flatten=True`, appearances
/// are baked into page content and all widgets are removed; hidden
/// widgets are skipped and their field names reported. Valued
/// widgets that cannot be drawn are kept as live fields and named
/// in `unflattenable`. Returns
/// `{output, flatten, filled, hidden_skipped, unflattenable}`.
#[pyfunction]
#[pyo3(signature = (path, output, values, flatten=false))]
fn fill_form(
    py: Python<'_>,
    path: &str,
    output: &str,
    values: &Bound<'_, PyDict>,
    flatten: bool,
) -> PyResult<Py<PyAny>> {
    let mut converted = std::collections::BTreeMap::new();
    for (key, value) in values.iter() {
        let name: String = key
            .extract()
            .map_err(|_| PyValueError::new_err("values keys must be strings"))?;
        if let Ok(text) = value.extract::<String>() {
            converted.insert(name, razorpdf_edit::FieldValue::Text(text));
        } else if let Ok(flag) = value.extract::<bool>() {
            converted.insert(name, razorpdf_edit::FieldValue::Bool(flag));
        } else {
            return Err(PyValueError::new_err(format!(
                "invalid value for field '{name}': expected a string or boolean"
            )));
        }
    }
    let count = converted.len();
    let (path, output) = (path.to_string(), output.to_string());
    let report = py
        .detach(|| {
            razorpdf_edit::fill_form_with_report(
                std::path::Path::new(&path),
                std::path::Path::new(&output),
                &converted,
                flatten,
            )
            .map_err(|e| e.to_string())
        })
        .map_err(PyRuntimeError::new_err)?;
    let value = serde_json::json!({
        "output": output,
        "flatten": flatten,
        "filled": count,
        "hidden_skipped": report.hidden_skipped,
        "unflattenable": report.unflattenable,
    });
    Ok(pythonize::pythonize(py, &value)?.unbind())
}

/// Redact-and-retype text occurrences in a PDF (bbox-based).
///
/// `rules` are `"find=>replace"` strings. The matching text is blanked
/// from the text layer, an opaque rectangle (`fill`, an `(r, g, b)`
/// tuple in 0..=1, default white) is painted over each occurrence, and
/// the replacement is drawn as real text at the original baseline.
/// `page` is a 1-based range spec such as `"1-3,7"` (default: all
/// pages); `font_size` overrides the fit-to-bbox size. Returns
/// `{output, replaced, overflowed, skipped}` — multi-span, rotated,
/// and overflowing matches are reported there, never silently edited.
/// This is not a layout rewrite.
#[pyfunction]
#[pyo3(signature = (path, output, rules, page=None, font_size=None, fill=None))]
fn replace_text(
    py: Python<'_>,
    path: &str,
    output: &str,
    rules: Vec<String>,
    page: Option<&str>,
    font_size: Option<f64>,
    fill: Option<(f32, f32, f32)>,
) -> PyResult<Py<PyAny>> {
    let mut parsed = Vec::with_capacity(rules.len());
    for spec in &rules {
        match spec.split_once("=>") {
            Some((find, replace)) if !find.is_empty() => parsed.push(razorpdf_edit::TextRule {
                find: find.to_string(),
                replace: replace.to_string(),
            }),
            Some(_) => {
                return Err(PyValueError::new_err(format!(
                    "invalid rule '{spec}': find text must not be empty"
                )));
            }
            None => {
                return Err(PyValueError::new_err(format!(
                    "invalid rule '{spec}': expected 'find=>replace'"
                )));
            }
        }
    }
    let (path, output, page) = (
        path.to_string(),
        output.to_string(),
        page.map(str::to_string),
    );
    let (fr, fg, fb) = fill.unwrap_or((1.0, 1.0, 1.0));
    let options = razorpdf_edit::ReplaceTextOptions {
        fill: [fr, fg, fb],
        font_size,
        ..razorpdf_edit::ReplaceTextOptions::default()
    };
    let report = py
        .detach(|| {
            razorpdf_edit::replace_text_with_options(
                std::path::Path::new(&path),
                std::path::Path::new(&output),
                &parsed,
                page.as_deref(),
                &options,
            )
            .map_err(|e| e.to_string())
        })
        .map_err(PyRuntimeError::new_err)?;
    Ok(pythonize::pythonize(py, &report)?.unbind())
}

/// Redraw one page via an image-capable VLM endpoint (experimental).
///
/// Renders the page, sends it plus `instruction` to the configured
/// OpenAI-compatible chat-completions endpoint, replaces the page with
/// the returned image, and (with `ocr=True`, the default) re-hydrates
/// an invisible text layer with tesseract when it is on PATH. The
/// endpoint must be declared image-capable (`image_response=True`);
/// text-only endpoints raise a clear error. `page` is 1-based.
/// Returns `{output, page, ocr, ocr_detail, image_bytes, width_px,
/// height_px}`.
#[pyfunction]
#[pyo3(signature = (
    path, output, page, instruction, vlm_url=None, vlm_model=None,
    api_key=None, image_response=false, ocr=true, dpi=150
))]
#[allow(clippy::too_many_arguments)]
fn redraw_page(
    py: Python<'_>,
    path: &str,
    output: &str,
    page: usize,
    instruction: &str,
    vlm_url: Option<&str>,
    vlm_model: Option<&str>,
    api_key: Option<&str>,
    image_response: bool,
    ocr: bool,
    dpi: u32,
) -> PyResult<Py<PyAny>> {
    let (path, output, instruction) = (
        path.to_string(),
        output.to_string(),
        instruction.to_string(),
    );
    let config = razorpdf_edit::RedrawConfig {
        vlm_url: vlm_url.map(str::to_string),
        vlm_model: vlm_model.map(str::to_string),
        api_key: api_key.map(str::to_string),
        image_response,
        ocr,
        dpi,
        ..razorpdf_edit::RedrawConfig::default()
    };
    let report = py
        .detach(|| {
            let rt = runtime()?;
            rt.block_on(async move {
                razorpdf_edit::redraw_page(
                    std::path::Path::new(&path),
                    std::path::Path::new(&output),
                    page,
                    &instruction,
                    &config,
                )
                .await
                .map_err(|e| e.to_string())
            })
        })
        .map_err(PyRuntimeError::new_err)?;
    Ok(pythonize::pythonize(py, &report)?.unbind())
}

/// Python module definition.
#[pymodule]
fn razorpdf(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(parse_file, m)?)?;
    m.add_function(wrap_pyfunction!(to_markdown, m)?)?;
    m.add_function(wrap_pyfunction!(search_chunks, m)?)?;
    m.add_function(wrap_pyfunction!(render_citation, m)?)?;
    m.add_function(wrap_pyfunction!(extract_schema, m)?)?;
    m.add_function(wrap_pyfunction!(diff_pdfs, m)?)?;
    m.add_function(wrap_pyfunction!(to_columnar_dict, m)?)?;
    m.add_function(wrap_pyfunction!(to_jsonl, m)?)?;
    m.add_function(wrap_pyfunction!(merge, m)?)?;
    m.add_function(wrap_pyfunction!(split, m)?)?;
    m.add_function(wrap_pyfunction!(rotate, m)?)?;
    m.add_function(wrap_pyfunction!(encrypt, m)?)?;
    m.add_function(wrap_pyfunction!(decrypt, m)?)?;
    m.add_function(wrap_pyfunction!(stamp, m)?)?;
    m.add_function(wrap_pyfunction!(watermark, m)?)?;
    m.add_function(wrap_pyfunction!(form_fields, m)?)?;
    m.add_function(wrap_pyfunction!(fill_form, m)?)?;
    m.add_function(wrap_pyfunction!(replace_text, m)?)?;
    m.add_function(wrap_pyfunction!(redraw_page, m)?)?;
    Ok(())
}
