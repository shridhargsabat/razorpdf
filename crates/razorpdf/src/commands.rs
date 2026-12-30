//! CLI command implementations (hybrid assembler live; MCP lands in Phase 5).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use razorpdf_core::{
    assembler, extractor, geometry, test_fixtures, triage,
    vlm::{HttpVlmProvider, MockVlmProvider, NoVlmProvider, TesseractProvider},
    OcrMode, ParserConfig,
};

/// Hybrid parse: assemble via fast path + VLM fallback, then emit.
#[allow(clippy::too_many_arguments)]
pub async fn parse(
    input: &str,
    output: Option<&str>,
    json: Option<&str>,
    vlm_url: Option<&str>,
    vlm_model: Option<&str>,
    mock_vlm: bool,
    ocr: Option<&str>,
    canvas_source: Option<&str>,
) -> Result<()> {
    let bytes = std::fs::read(input).with_context(|| format!("read {input}"))?;
    let mut config = ParserConfig::default();
    // Explicit --ocr wins over RAZORPDF_OCR; invalid values error here
    // rather than silently falling back.
    config.vlm.ocr = OcrMode::resolve(ocr).map_err(anyhow::Error::msg)?;
    if let Some(url) = vlm_url {
        config.vlm.url = Some(url.to_string());
    }
    if let Some(model) = vlm_model {
        config.vlm.model = model.to_string();
    }
    if canvas_source == Some("auto") {
        config.vlm.canvas_source = razorpdf_core::vlm::cropper::CanvasSource::Auto;
    }

    if mock_vlm {
        let doc =
            assembler::assemble_document(&bytes, input, &config, Arc::new(MockVlmProvider::new()))
                .await?;
        return emit(output, json, &doc);
    }

    // --ocr tesseract (or RAZORPDF_OCR=tesseract) wins over --vlm-url.
    if config.vlm.ocr.is_tesseract() {
        let ocr_provider = TesseractProvider::from_config(&config.vlm);
        tracing::info!(
            binary = ocr_provider.binary(),
            language = ocr_provider.language(),
            "offline OCR fallback enabled"
        );
        let doc =
            assembler::assemble_document(&bytes, input, &config, Arc::new(ocr_provider)).await?;
        return emit(output, json, &doc);
    }

    if config.vlm.url.is_some() || std::env::var("RAZORPDF_VLM_URL").is_ok() {
        let http = HttpVlmProvider::new(config.vlm.clone())?;
        tracing::info!(
            endpoint = http.endpoint(),
            model = config.vlm.model,
            "VLM fallback enabled"
        );
        let doc = assembler::assemble_document(&bytes, input, &config, Arc::new(http)).await?;
        return emit(output, json, &doc);
    }

    let doc = assembler::assemble_document(&bytes, input, &config, Arc::new(NoVlmProvider)).await?;
    if doc.vlm_fallback_regions > 0 {
        eprintln!(
            "warning: {} region(s) need VLM but none is configured; raw-text fallback used \
             (pass --vlm-url, --ocr tesseract or --mock-vlm)",
            doc.vlm_fallback_regions
        );
    }
    emit(output, json, &doc)
}

fn emit(
    output: Option<&str>,
    json: Option<&str>,
    doc: &razorpdf_core::ParsedDocument,
) -> Result<()> {
    if let Some(path) = output {
        std::fs::write(path, &doc.markdown).with_context(|| format!("write {path}"))?;
    } else {
        print!("{}", doc.markdown);
    }
    if let Some(path) = json {
        std::fs::write(path, serde_json::to_string_pretty(&doc)?)
            .with_context(|| format!("write {path}"))?;
    }
    Ok(())
}

/// Assemble offline (fast path + raw-text fallbacks, no VLM calls).
async fn assemble_offline(input: &str) -> Result<razorpdf_core::ParsedDocument> {
    let bytes = std::fs::read(input).with_context(|| format!("read {input}"))?;
    let config = ParserConfig::default();
    assembler::assemble_document(&bytes, input, &config, Arc::new(NoVlmProvider)).await
}

/// Extract structured JSON for a schema (file path or inline `{...}`).
pub async fn schema(input: &str, schema_arg: &str, output: Option<&str>) -> Result<()> {
    let text = if schema_arg.trim_start().starts_with('{') {
        schema_arg.to_string()
    } else {
        std::fs::read_to_string(schema_arg).with_context(|| format!("read {schema_arg}"))?
    };
    let schema: serde_json::Value =
        serde_json::from_str(&text).with_context(|| "parse schema JSON")?;
    let doc = assemble_offline(input).await?;
    let result = extractor::extract_with_schema(&doc, &schema)?;
    let pretty = serde_json::to_string_pretty(&result)?;
    if let Some(path) = output {
        std::fs::write(path, &pretty).with_context(|| format!("write {path}"))?;
    } else {
        println!("{pretty}");
    }
    Ok(())
}

/// Diff two revisions: Markdown redline by default, structured JSON with `--json`.
pub async fn diff(old: &str, new: &str, as_json: bool, output: Option<&str>) -> Result<()> {
    let old_doc = assemble_offline(old).await?;
    let new_doc = assemble_offline(new).await?;
    let report = razorpdf_core::emitter::diff_documents(&old_doc, &new_doc);
    let text = if as_json {
        serde_json::to_string_pretty(&report)?
    } else {
        razorpdf_core::emitter::to_markdown_diff(&report)
    };
    if let Some(path) = output {
        std::fs::write(path, &text).with_context(|| format!("write {path}"))?;
    } else {
        print!("{text}");
    }
    Ok(())
}

/// Emit grounded chunks as newline-delimited JSON.
pub async fn jsonl(input: &str, output: Option<&str>) -> Result<()> {
    let doc = assemble_offline(input).await?;
    let text = razorpdf_core::emitter::chunks_to_jsonl(&doc.chunks)?;
    if let Some(path) = output {
        std::fs::write(path, &text).with_context(|| format!("write {path}"))?;
    } else {
        print!("{text}");
    }
    Ok(())
}

/// Print per-page layout stats and triage decisions in a terminal table.
pub fn inspect(input: &str) -> Result<()> {
    let bytes = std::fs::read(input).with_context(|| format!("read {input}"))?;
    let config = ParserConfig::default();
    let pages = extractor::extract_document(&bytes, input)?;
    println!(
        "{:>4} {:>6} {:>8} {:>6} {:>6} {:>8} {:>6} {:>7} ver",
        "page", "spans", "vectors", "lines", "tables", "med_font", "S(R)", "regions"
    );
    for page in &pages {
        let lines =
            geometry::merge_spans_to_lines_with_threshold(&page.spans, config.line_merge_overlap)?;
        let med = geometry::median_font_size(&lines);
        let tables = geometry::detect_all_tables(
            &page.vectors,
            &page.spans,
            &lines,
            geometry::body_font_size(&lines),
            &page.filled_rects,
        );
        let triage = triage::score_page(page, &config)?;
        let verdict = if triage.fallback_regions.is_empty() {
            "fast"
        } else {
            "vlm"
        };
        println!(
            "{:>4} {:>6} {:>8} {:>6} {:>6} {:>8.1} {:>5.2} {:>7} {verdict}",
            page.page_index,
            page.spans.len(),
            page.vectors.len(),
            lines.len(),
            tables.len(),
            med,
            triage.score,
            triage.fallback_regions.len(),
        );
        for (r, region) in triage.fallback_regions.iter().enumerate() {
            println!(
                "  region {r}: {:?} S={:.2} bbox=[{:.0},{:.0},{:.0},{:.0}]",
                region.reason,
                region.score,
                region.content_bbox.x0,
                region.content_bbox.y0,
                region.content_bbox.x1,
                region.content_bbox.y1,
            );
        }
    }
    Ok(())
}

/// Benchmark fast-path throughput on a synthetic N-page document.
///
/// Three untimed warmup runs (CPU governor ramp + rayon pool + allocator),
/// then three timed full assemblies (extract → triage → blocks → chunks)
/// with no VLM provider; the reported number is the MEDIAN, so a single
/// noisy sample on a shared host cannot swing the result.
pub async fn bench(pages: usize, as_json: bool) -> Result<()> {
    if pages == 0 {
        anyhow::bail!("--pages must be at least 1");
    }
    const TIMED_RUNS: usize = 3;
    let config = ParserConfig::default();
    let build_started = std::time::Instant::now();
    let pdf = test_fixtures::mixed_paper_pdf(pages);
    let build_ms = build_started.elapsed().as_secs_f64() * 1000.0;

    let vlm = Arc::new(NoVlmProvider);
    // Warmup (governor ramp, rayon pool, allocator) — untimed.
    for _ in 0..TIMED_RUNS {
        assembler::assemble_document(&pdf, "bench.pdf", &config, Arc::clone(&vlm)).await?;
    }

    let extract_started = std::time::Instant::now();
    let extracted = extractor::extract_document(&pdf, "bench.pdf")?;
    let extract_ms = extract_started.elapsed().as_secs_f64() * 1000.0;
    let spans: usize = extracted.iter().map(|p| p.spans.len()).sum();

    let mut samples = Vec::with_capacity(TIMED_RUNS);
    let mut last_doc = None;
    for _ in 0..TIMED_RUNS {
        let started = std::time::Instant::now();
        let doc =
            assembler::assemble_document(&pdf, "bench.pdf", &config, Arc::clone(&vlm)).await?;
        samples.push(started.elapsed().as_secs_f64() * 1000.0);
        last_doc = Some(doc);
    }
    let doc = last_doc.expect("at least one timed run");
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let elapsed_ms = samples[TIMED_RUNS / 2];
    let pages_per_sec = pages as f64 / elapsed_ms * 1000.0;
    let ms_per_page = elapsed_ms / pages as f64;

    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "pages": pages,
                "pdf_bytes": pdf.len(),
                "build_ms": build_ms,
                "extract_ms": extract_ms,
                "elapsed_ms": elapsed_ms,
                "pages_per_sec": pages_per_sec,
                "ms_per_page": ms_per_page,
                "spans": spans,
                "chunks": doc.chunks.len(),
                "fast_path_pages": doc.fast_path_pages,
                "vlm_fallback_regions": doc.vlm_fallback_regions,
            }))?
        );
    } else {
        println!(
            "razorpdf bench: {pages}-page mixed paper (fast path, no VLM; median of {TIMED_RUNS})"
        );
        println!("  pdf bytes      : {}", pdf.len());
        println!("  fixture build  : {build_ms:.1} ms");
        println!("  extraction     : {extract_ms:.1} ms");
        println!("  full assembly  : {elapsed_ms:.1} ms");
        println!("  throughput     : {pages_per_sec:.1} pages/sec ({ms_per_page:.2} ms/page)");
        println!("  spans / chunks : {spans} / {}", doc.chunks.len());
        println!(
            "  fast pages     : {}  (vlm regions: {})",
            doc.fast_path_pages, doc.vlm_fallback_regions
        );
    }
    Ok(())
}

/// Print one JSON report line to stdout.
fn print_report<T: serde::Serialize>(report: &T) -> Result<()> {
    println!("{}", serde_json::to_string(report)?);
    Ok(())
}

/// Merge PDFs in order into one output (one JSON report on stdout).
pub fn merge(inputs: Vec<PathBuf>, output: &Path, bookmarks: bool) -> Result<()> {
    let report = razorpdf_edit::merge(&inputs, output, bookmarks)?;
    print_report(&report)
}

/// Split 1-based page ranges out of a PDF (one JSON report on stdout).
pub fn split(input: &Path, ranges: &str, output: &Path, rotate: Option<i32>) -> Result<()> {
    let report = razorpdf_edit::split(input, ranges, output, rotate)?;
    print_report(&report)
}

/// Rotate pages by 90/180/270 degrees (one JSON report on stdout).
pub fn rotate(input: &Path, pages: Option<&str>, degrees: i32, output: &Path) -> Result<()> {
    let report = razorpdf_edit::rotate(input, pages, degrees, output)?;
    print_report(&report)
}

/// AES-256 encrypt a PDF (one JSON report on stdout; never echoes passwords).
pub fn encrypt(
    input: &Path,
    output: &Path,
    user_password: &str,
    owner_password: &str,
) -> Result<()> {
    razorpdf_edit::encrypt(input, output, user_password, owner_password)?;
    print_report(&serde_json::json!({"output": output}))?;
    Ok(())
}

/// Decrypt a PDF (one JSON report on stdout; never echoes the password).
pub fn decrypt(input: &Path, output: &Path, password: &str) -> Result<()> {
    razorpdf_edit::decrypt(input, output, password)?;
    print_report(&serde_json::json!({"output": output}))?;
    Ok(())
}

/// Parse a `--color` spec: `"r,g,b"` floats in 0..=1, or `"#RRGGBB"`.
pub fn parse_color(spec: &str) -> Result<[f32; 3]> {
    let spec = spec.trim();
    if let Some(hex) = spec.strip_prefix('#') {
        // Parse from bytes: slicing a `&str` at byte indices inside a
        // multi-byte char panics, which would kill e.g. the MCP server.
        let bytes = hex.as_bytes();
        if bytes.len() != 6 {
            anyhow::bail!("invalid colour '{spec}': expected #RRGGBB or r,g,b");
        }
        let hex_val = |b: u8| -> Option<u8> {
            match b {
                b'0'..=b'9' => Some(b - b'0'),
                b'a'..=b'f' => Some(b - b'a' + 10),
                b'A'..=b'F' => Some(b - b'A' + 10),
                _ => None,
            }
        };
        let mut rgb = [0f32; 3];
        for (i, component) in rgb.iter_mut().enumerate() {
            let (hi, lo) = (bytes[i * 2], bytes[i * 2 + 1]);
            let byte = match (hex_val(hi), hex_val(lo)) {
                (Some(hi), Some(lo)) => hi * 16 + lo,
                _ => anyhow::bail!("invalid colour '{spec}': expected #RRGGBB or r,g,b"),
            };
            *component = f32::from(byte) / 255.0;
        }
        return Ok(rgb);
    }
    let parts: Vec<&str> = spec.split(',').collect();
    if parts.len() != 3 {
        anyhow::bail!("invalid colour '{spec}': expected #RRGGBB or r,g,b");
    }
    let mut rgb = [0f32; 3];
    for (i, part) in parts.iter().enumerate() {
        let value: f32 = part
            .trim()
            .parse()
            .map_err(|_| anyhow::anyhow!("invalid colour '{spec}': '{part}' is not a number"))?;
        if !value.is_finite() || !(0.0..=1.0).contains(&value) {
            anyhow::bail!("invalid colour '{spec}': components must be in 0..=1");
        }
        rgb[i] = value;
    }
    Ok(rgb)
}

/// Stamp text or an image onto pages (one JSON report on stdout).
pub fn stamp(args: &crate::StampArgs) -> Result<()> {
    let report = match (&args.text, &args.image) {
        (Some(_), Some(_)) => {
            anyhow::bail!("exactly one of --text or --image is required, not both");
        }
        (None, None) => {
            anyhow::bail!("exactly one of --text or --image is required");
        }
        (Some(text), None) => razorpdf_edit::stamp_text(
            &args.input,
            &args.output,
            args.page.as_deref(),
            text,
            args.x,
            args.y,
            args.font_size,
            args.rotation,
            args.opacity,
            parse_color(&args.color)?,
            &args.font,
        )?,
        (None, Some(image)) => razorpdf_edit::stamp_image(
            &args.input,
            &args.output,
            args.page.as_deref(),
            image,
            args.x,
            args.y,
            args.width,
            args.height,
            args.opacity,
        )?,
    };
    print_report(&report)
}

/// Overlay/underlay a one-page stamp PDF (one JSON report on stdout).
pub fn watermark(input: &Path, output: &Path, stamp: &Path, under: bool) -> Result<()> {
    let report = razorpdf_edit::watermark(input, output, stamp, under)?;
    print_report(&report)
}

/// List AcroForm fields (JSON on stdout).
pub fn fields(input: &Path) -> Result<()> {
    let fields = razorpdf_edit::list_fields(input)?;
    print_report(&serde_json::json!({"input": input, "fields": fields}))
}

/// Fill AcroForm fields from a JSON values file (one JSON report).
pub fn fill_form(input: &Path, output: &Path, values_path: &Path, flatten: bool) -> Result<()> {
    print_report(&fill_form_json(input, output, values_path, flatten)?)
}

/// The JSON report [`fill_form`] prints, including the names of
/// hidden fields skipped by flattening (`hidden_skipped`, N14) and
/// valued fields flatten could not draw and kept live
/// (`unflattenable`, D8 residual).
fn fill_form_json(
    input: &Path,
    output: &Path,
    values_path: &Path,
    flatten: bool,
) -> Result<serde_json::Value> {
    let text = std::fs::read_to_string(values_path)
        .with_context(|| format!("read values {}", values_path.display()))?;
    let raw: std::collections::BTreeMap<String, serde_json::Value> =
        serde_json::from_str(&text).with_context(|| "parse values JSON object")?;
    let mut values = std::collections::BTreeMap::new();
    for (name, value) in raw {
        let converted = match &value {
            serde_json::Value::String(text) => razorpdf_edit::FieldValue::Text(text.clone()),
            serde_json::Value::Bool(flag) => razorpdf_edit::FieldValue::Bool(*flag),
            _ => anyhow::bail!("invalid value for field '{name}': expected a string or boolean"),
        };
        values.insert(name, converted);
    }
    let count = values.len();
    let report = razorpdf_edit::fill_form_with_report(input, output, &values, flatten)?;
    Ok(serde_json::json!({
        "output": output,
        "flatten": flatten,
        "filled": count,
        "hidden_skipped": report.hidden_skipped,
        "unflattenable": report.unflattenable,
    }))
}

/// Parse one `--rule "find=>replace"` value (first `=>` splits; the
/// replacement may be empty and may itself contain `=>`).
pub fn parse_text_rule(spec: &str) -> Result<razorpdf_edit::TextRule> {
    match spec.split_once("=>") {
        Some((find, replace)) if !find.is_empty() => Ok(razorpdf_edit::TextRule {
            find: find.to_string(),
            replace: replace.to_string(),
        }),
        Some(_) => anyhow::bail!("invalid --rule '{spec}': find text must not be empty"),
        None => anyhow::bail!("invalid --rule '{spec}': expected 'find=>replace'"),
    }
}

/// Redact-and-retype text occurrences (one JSON report on stdout).
pub fn replace_text(args: &crate::ReplaceTextArgs) -> Result<()> {
    let mut rules = Vec::with_capacity(args.rules.len());
    for spec in &args.rules {
        rules.push(parse_text_rule(spec)?);
    }
    let options = razorpdf_edit::ReplaceTextOptions {
        fill: parse_color(&args.fill)?,
        text_color: parse_color(&args.text_color)?,
        font_size: args.font_size,
    };
    let report = razorpdf_edit::replace_text_with_options(
        &args.input,
        &args.output,
        &rules,
        args.page.as_deref(),
        &options,
    )?;
    print_report(&report)
}

/// Redraw one page via an image-capable VLM endpoint (one JSON report).
pub async fn redraw(args: &crate::RedrawArgs) -> Result<()> {
    let config = razorpdf_edit::RedrawConfig {
        vlm_url: args.vlm_url.clone(),
        vlm_model: args.vlm_model.clone(),
        image_response: args.image_response,
        ocr: !args.no_ocr,
        dpi: args.dpi,
        ..razorpdf_edit::RedrawConfig::default()
    };
    let report = razorpdf_edit::redraw_page(
        &args.input,
        &args.output,
        args.page,
        &args.instruction,
        &config,
    )
    .await?;
    print_report(&report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_color_multibyte_hex_errors_without_panicking() {
        // Each of these is 6 bytes but not 6 hex digits / splits a char
        // when sliced as `&str[..]`; all must be a typed Err, never a panic.
        for spec in ["#ééé", "#aé12é", "#€€", "#12é456"] {
            let err = parse_color(spec).expect_err("multibyte hex must fail");
            assert!(err.to_string().contains("invalid colour"), "{spec}: {err}");
        }
        assert_eq!(
            parse_color("#FF8000").expect("valid hex"),
            [1.0, 128.0 / 255.0, 0.0]
        );
        assert_eq!(parse_color("#ff8000").expect("lowercase hex").len(), 3);
        assert!(parse_color("#GGGGGG").is_err());
        assert!(parse_color("#FFF").is_err());
    }

    /// Minimal one-page PDF whose only field is a text widget with
    /// `/F 36` (Print|NoView — hidden for flatten purposes, N14).
    /// Hand-assembled with a computed xref table: this crate has no
    /// lopdf dependency to build fixtures with.
    fn hidden_field_pdf() -> Vec<u8> {
        one_widget_pdf("SecretField", "shh-value", "[72 620 272 640]", Some(36))
    }

    /// Same hand-assembled shape with a caller-chosen widget: `flags`
    /// is the `/F` bitfield (None = visible widget).
    fn one_widget_pdf(name: &str, value: &str, rect: &str, flags: Option<u32>) -> Vec<u8> {
        fn stream_obj(dict: &str, body: &[u8]) -> Vec<u8> {
            let mut obj = format!("<< {dict} /Length {} >>\nstream\n", body.len()).into_bytes();
            obj.extend_from_slice(body);
            obj.extend_from_slice(b"\nendstream");
            obj
        }
        let fields = flags.map_or_else(String::new, |f| format!("/F {f} "));
        let widget = format!(
            "<< /Type /Annot /Subtype /Widget /FT /Tx /T ({name}) /V ({value}) \
             /Rect {rect} {fields}/DA (/Helv 12 Tf 0 g) /AP << /N 7 0 R >> >>"
        )
        .into_bytes();
        let objs: Vec<Vec<u8>> = vec![
            b"<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [5 0 R] >> >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R /Annots [5 0 R] /Resources << /Font << /F1 6 0 R >> >> >>".to_vec(),
            stream_obj("", b"BT /F1 11 Tf 72 700 Td (Hidden page) Tj ET"),
            widget,
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>".to_vec(),
            stream_obj(
                "/Type /XObject /Subtype /Form /BBox [0 0 200 20] /Resources << /Font << /F1 6 0 R >> >>",
                b"BT /F1 11 Tf 2 5 Td (shh-value) Tj ET",
            ),
        ];
        let mut out = b"%PDF-1.7\n".to_vec();
        let mut offsets = Vec::new();
        for (i, obj) in objs.iter().enumerate() {
            offsets.push(out.len());
            out.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
            out.extend_from_slice(obj);
            out.extend_from_slice(b"\nendobj\n");
        }
        let xref = out.len();
        out.extend_from_slice(
            format!("xref\n0 {}\n0000000000 65535 f \n", objs.len() + 1).as_bytes(),
        );
        for offset in &offsets {
            out.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
        }
        out.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
                objs.len() + 1
            )
            .as_bytes(),
        );
        out
    }

    #[test]
    fn fill_form_flatten_report_names_hidden_skipped_n14() {
        // N14: the CLI report must name hidden fields skipped by
        // flattening — pre-fix `fill_form` discarded the report and
        // the value vanished with no mention.
        let dir = std::env::temp_dir().join(format!("razorpdf-cmd-n14-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let src = dir.join("hidden.pdf");
        std::fs::write(&src, hidden_field_pdf()).expect("write fixture");
        // Non-vacuity: the fixture really carries the hidden field.
        let before = razorpdf_edit::list_fields(&src).expect("list fixture fields");
        assert_eq!(before.len(), 1, "{before:?}");
        assert_eq!(before[0].name, "SecretField", "{before:?}");
        let values_path = dir.join("values.json");
        std::fs::write(&values_path, r#"{"SecretField": "new-value"}"#).expect("write values");

        let out = dir.join("out.pdf");
        let report = fill_form_json(&src, &out, &values_path, true).expect("fill flatten");
        assert_eq!(
            report["hidden_skipped"],
            serde_json::json!(["SecretField"]),
            "N14: hidden skip must reach the CLI report: {report}"
        );
        assert_eq!(report["filled"], 1, "{report}");
        assert_eq!(report["flatten"], true, "{report}");
        assert_eq!(
            report["unflattenable"],
            serde_json::json!([]),
            "hidden fixture must not report unflattenable: {report}"
        );
        assert!(out.exists(), "flattened output must exist");
        assert!(
            razorpdf_edit::list_fields(&out)
                .expect("list flattened")
                .is_empty(),
            "N14: flattened output keeps no fields"
        );

        // Without flatten nothing is skipped: key present, empty list.
        let out2 = dir.join("out2.pdf");
        let report2 = fill_form_json(&src, &out2, &values_path, false).expect("fill no flatten");
        assert_eq!(
            report2["hidden_skipped"],
            serde_json::json!([]),
            "{report2}"
        );
        assert_eq!(report2["unflattenable"], serde_json::json!([]), "{report2}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fill_form_flatten_report_names_unflattenable() {
        // D8 residual surface: a valued, visible widget that cannot
        // be drawn (degenerate zero-width /Rect) is KEPT as a live
        // field by flatten and must be named in the CLI report's
        // `unflattenable` — pre-fix the CLI discarded it.
        let dir = std::env::temp_dir().join(format!("razorpdf-cmd-unflat-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let src = dir.join("stuck.pdf");
        std::fs::write(
            &src,
            one_widget_pdf("StuckField", "KeepMe99", "[72 620 72 640]", None),
        )
        .expect("write fixture");
        // Non-vacuity: the fixture really carries the valued field.
        let before = razorpdf_edit::list_fields(&src).expect("list fixture fields");
        assert_eq!(before.len(), 1, "{before:?}");
        assert_eq!(before[0].name, "StuckField", "{before:?}");
        assert_eq!(before[0].value.as_deref(), Some("KeepMe99"), "{before:?}");
        let values_path = dir.join("values.json");
        std::fs::write(&values_path, r#"{"StuckField": "KeepMe99"}"#).expect("write values");

        let out = dir.join("out.pdf");
        let report = fill_form_json(&src, &out, &values_path, true).expect("fill flatten");
        assert_eq!(
            report["unflattenable"],
            serde_json::json!(["StuckField"]),
            "kept valued field must reach the CLI report: {report}"
        );
        assert_eq!(report["hidden_skipped"], serde_json::json!([]), "{report}");
        // The kept field survives as a live field with its value.
        let kept = razorpdf_edit::list_fields(&out).expect("list flattened");
        assert_eq!(kept.len(), 1, "{kept:?}");
        assert_eq!(kept[0].name, "StuckField", "{kept:?}");
        assert_eq!(kept[0].value.as_deref(), Some("KeepMe99"), "{kept:?}");

        // Without flatten nothing is kept back: key present, empty list.
        let out2 = dir.join("out2.pdf");
        let report2 = fill_form_json(&src, &out2, &values_path, false).expect("fill no flatten");
        assert_eq!(report2["unflattenable"], serde_json::json!([]), "{report2}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
