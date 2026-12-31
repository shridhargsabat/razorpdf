//! Bbox redact-and-retype text replacement.
//!
//! Honest scope: this is NOT a layout rewrite. Occurrences are located
//! with razorpdf-core span geometry (bbox + font size), the matching
//! text-showing operators are rewritten in the content stream (so the
//! old string leaves the text layer) with a `TJ` adjustment equal to
//! the removed advance width so trailing text keeps its position. The
//! advance widths are the font's own `/Widths` when present, else the
//! per-face base-14 AFM table (by `/BaseFont`), honouring
//! `Tc`/`Tw`/`Tz`; the replacement rectangle and drawn text are
//! placed from the matched operator's own origin plus its real prefix
//! advance. Matches whose text lives inside a Form XObject (`Do`) are
//! refused (reported skipped) rather than blanking a look-alike page
//! operator, and a hit is only claimed when its baseline matches the
//! candidate baseline within a small fraction of the font size — a
//! neighbouring line's occurrence is never claimed. An opaque
//! rectangle is painted over the occurrence and the replacement is
//! drawn as real text (base-14 Helvetica, `Tj`) at that baseline.
//! Each located occurrence is claimed by exactly one candidate
//! (nearest unclaimed hit; equidistant hits are skipped as ambiguous).
//! Matches that span multiple spans, run rotated/vertical, overflow
//! their bbox, live in a content stream that cannot be round-tripped
//! safely (strict decode failure or an inline image `BI`), or whose
//! content-stream operator cannot be located (unsupported font
//! encoding) are reported in [`ReplaceReport`] instead of being
//! edited wrongly. The input file is never modified.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use lopdf::content::{Content, Operation};
use lopdf::{Dictionary, Object, ObjectId};
use serde::Serialize;

use crate::{
    add_page_content, add_page_resource, decode_content_guarded, escape_pdf_literal,
    expand_content_refs, fmt_num, guard_content_parse, load, materialise_inherited_page_attrs,
    page_box, parse_page_range, save, winansi_byte, winansi_bytes, ContentDecodeFailure, EditError,
    MAX_EXPANDED_CONTENT_REFS,
};

/// One find/replace pair for [`replace_text`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TextRule {
    /// Exact substring to find (must be non-empty).
    pub find: String,
    /// Replacement text drawn over the match (may be empty = redaction).
    pub replace: String,
}

/// Options for [`replace_text_with_options`].
#[derive(Debug, Clone, PartialEq)]
pub struct ReplaceTextOptions {
    /// Opaque rectangle fill `[r, g, b]` in 0..=1 (default white).
    pub fill: [f32; 3],
    /// Colour of the replacement text `[r, g, b]` in 0..=1 (default black).
    pub text_color: [f32; 3],
    /// Explicit replacement font size in points. When `None`, the size is
    /// `min(original, size that fits the bbox width)` (shrinking below
    /// [`MIN_FONT_SIZE`] is reported as overflow instead of drawing).
    pub font_size: Option<f64>,
}

impl Default for ReplaceTextOptions {
    fn default() -> Self {
        Self {
            fill: [1.0, 1.0, 1.0],
            text_color: [0.0, 0.0, 0.0],
            font_size: None,
        }
    }
}

/// Smallest font size the auto-fit shrink will use; below it a wide
/// replacement is reported as overflowed rather than drawn unreadably.
const MIN_FONT_SIZE: f64 = 4.0;
/// Resource name of the replacement font on edited pages.
const REPLACE_FONT_NAME: &[u8] = b"RZPDRplFont";

/// One completed replacement (page + top-left bbox in PDF points).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Replacement {
    /// 1-based page number.
    pub page: usize,
    /// Occurrence bbox `[x0, y0, x1, y1]`, top-left origin.
    pub bbox: [f64; 4],
    /// Text that was found.
    pub find: String,
    /// Text that was drawn.
    pub replace: String,
    /// Font size the replacement was drawn at.
    pub font_size: f64,
}

/// A replacement that did not fit its bbox; the original text was left
/// untouched (not blanked, not painted over).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct OverflowedReplacement {
    /// 1-based page number.
    pub page: usize,
    /// Occurrence bbox `[x0, y0, x1, y1]`, top-left origin.
    pub bbox: [f64; 4],
    /// Text that was found.
    pub find: String,
    /// Replacement that did not fit.
    pub replace: String,
    /// Width (points) the replacement needs at `font_size`.
    pub required_width: f64,
    /// Font size at which the width overflows (`MIN_FONT_SIZE` for the
    /// auto-fit path, the explicit override otherwise).
    pub font_size: f64,
}

/// A match that was deliberately not edited, with the reason.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SkippedReplacement {
    /// 1-based page number.
    pub page: usize,
    /// Occurrence/group bbox `[x0, y0, x1, y1]` (top-left origin), when a
    /// single span location is known.
    pub bbox: Option<[f64; 4]>,
    /// Text that was found.
    pub find: String,
    /// Replacement that was not applied.
    pub replace: String,
    /// Why the match was skipped (multi-span, rotated/vertical, or the
    /// matching content operator could not be located).
    pub reason: String,
}

/// Report returned by [`replace_text`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ReplaceReport {
    /// Output path written.
    pub output: PathBuf,
    /// Replacements applied (original blanked, rect painted, text drawn).
    pub replaced: Vec<Replacement>,
    /// Matches whose replacement did not fit the bbox (left untouched).
    pub overflowed: Vec<OverflowedReplacement>,
    /// Matches skipped by the ambiguity guards (left untouched).
    pub skipped: Vec<SkippedReplacement>,
}

/// A located occurrence that passed the span guards and awaits the
/// content-stream blanking check.
#[derive(Debug)]
struct Candidate {
    page: usize,
    bbox_tl: [f64; 4],
    find: String,
    find_bytes: Vec<u8>,
    replace: String,
    font_size: f64,
    /// Span font size before any auto-fit shrink (baseline tolerance
    /// and fit decisions are relative to the original line).
    orig_font_size: f64,
    /// True when `font_size` came from the explicit override rather
    /// than auto-fit: a replacement wider than the real-width rect
    /// is then reported overflowed instead of silently shrunk.
    explicit_size: bool,
    baseline_pdf_y: f64,
    /// Real-width placement filled in by `blank_candidates` from the
    /// matched operator's own origin: PDF-space (x, baseline y) of
    /// the match start and the match's real advance width in points.
    paint_origin_pdf: Option<(f64, f64)>,
    paint_width_pt: f64,
}

/// Accumulator for [`collect_page_candidates`] outputs.
#[derive(Debug, Default)]
struct CollectOut {
    candidates: Vec<Candidate>,
    overflowed: Vec<OverflowedReplacement>,
    skipped: Vec<SkippedReplacement>,
}

/// Non-overlapping occurrences of `needle` in `haystack` (byte offsets).
fn occurrences(haystack: &[u8], needle: &[u8]) -> Vec<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut start = 0usize;
    while start + needle.len() <= haystack.len() {
        match haystack[start..]
            .windows(needle.len())
            .position(|w| w == needle)
        {
            Some(offset) => {
                out.push(start + offset);
                start += offset + needle.len();
            }
            None => break,
        }
    }
    out
}

fn text_width(text: &str, size: f64) -> f64 {
    // The replacement is drawn in base-14 Helvetica, so its fitting
    // width is the real Helvetica advance, not an average estimate.
    removed_width_thousandths(&winansi_bytes(text)) * size / 1000.0
}

fn validate_color_named(color: [f32; 3], what: &str) -> Result<[f32; 3], EditError> {
    for component in color {
        if !component.is_finite() || !(0.0..=1.0).contains(&component) {
            return Err(EditError::InvalidColor {
                color: format!("{color:?}"),
                reason: format!("{what} components must be finite numbers in 0..=1"),
            });
        }
    }
    Ok(color)
}

/// Serialise `doc` restricted to `selected` pages (the `/Pages`
/// `/Kids`/`/Count` rewritten; other objects stay in the file but
/// unreachable from the page tree). Extraction fallback only: the
/// returned bytes name exactly the selected pages, in order.
fn selected_pages_bytes(doc: &lopdf::Document, selected: &[usize]) -> Option<Vec<u8>> {
    let mut filtered = doc.clone();
    let pages = filtered.get_pages();
    let kids: Vec<Object> = selected
        .iter()
        .filter_map(|n| pages.get(&(*n as u32)))
        .map(|&id| Object::Reference(id))
        .collect();
    if kids.is_empty() || kids.len() != selected.len() {
        return None;
    }
    let catalog_id = filtered.trailer.get(b"Root").ok()?.as_reference().ok()?;
    let pages_id = {
        let catalog = filtered.get_object(catalog_id).ok()?.as_dict().ok()?;
        catalog.get(b"Pages").ok()?.as_reference().ok()?
    };
    let count = kids.len() as i64;
    let node = filtered.get_object_mut(pages_id).ok()?.as_dict_mut().ok()?;
    node.set("Kids", Object::Array(kids));
    node.set("Count", Object::Integer(count));
    let mut buf = Vec::new();
    filtered.save_to(&mut buf).ok()?;
    Some(buf)
}

/// Extract span geometry for the SELECTED pages only, in selected
/// order. Whole-document extraction is tried first (unchanged
/// common path). Core extraction panics are caught (a crafted
/// inline image makes lopdf unwrap inside the core parser — N8)
/// and whole-document failures fall back to extracting a
/// selected-pages-only serialisation, so a broken/cyclic
/// UNSELECTED page (its `/Contents` failing core with "page
/// contents") cannot block an edit on other pages (0.4.7). When
/// the fallback also fails, the ORIGINAL failure surfaces: an
/// ordinary extraction error as [`EditError::Extract`] (unchanged
/// behaviour for a broken selected page), a panic as a typed
/// [`EditError::Parse`] naming the panic.
fn extract_selected_pages(
    doc: &lopdf::Document,
    bytes: &[u8],
    selected: &[usize],
    input: &Path,
) -> Result<Vec<razorpdf_core::RawPageElements>, EditError> {
    let source = input.to_string_lossy().into_owned();
    let whole = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        razorpdf_core::extractor::extract_document(bytes, &source)
    }));
    match whole {
        Ok(Ok(pages)) => {
            // Whole-document extraction is in DOCUMENT order, but
            // `selected` preserves SPEC order (`parse_page_range`
            // contract: "2,1" -> [2, 1]) and the caller zips the
            // returned pages against it positionally. Reorder by
            // page number so spec order survives; filtering in
            // document order paired page 2's geometry with page 1
            // (and vice versa), skipping every replacement.
            let mut by_page_no: HashMap<usize, razorpdf_core::RawPageElements> = pages
                .into_iter()
                .enumerate()
                .map(|(i, page)| (i + 1, page))
                .collect();
            Ok(selected
                .iter()
                .filter_map(|page_no| by_page_no.remove(page_no))
                .collect())
        }
        first => {
            if let Some(filtered_bytes) = selected_pages_bytes(doc, selected) {
                let retry = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    razorpdf_core::extractor::extract_document(&filtered_bytes, &source)
                }));
                if let Ok(Ok(pages)) = retry {
                    if pages.len() == selected.len() {
                        return Ok(pages);
                    }
                }
            }
            match first {
                Ok(Err(e)) => Err(EditError::Extract {
                    path: input.to_path_buf(),
                    reason: e.to_string(),
                }),
                Err(payload) => {
                    let message = if let Some(text) = payload.downcast_ref::<&str>() {
                        (*text).to_string()
                    } else if let Some(text) = payload.downcast_ref::<String>() {
                        text.clone()
                    } else {
                        "unknown panic payload".to_string()
                    };
                    Err(EditError::Parse {
                        path: input.to_path_buf(),
                        source: lopdf::Error::Syntax(format!(
                            "content stream decoding panicked in the PDF parser: {message}"
                        )),
                    })
                }
                Ok(Ok(_)) => unreachable!("successful extraction handled above"),
            }
        }
    }
}

/// Replace text occurrences in `input`, writing `out` (see module docs).
///
/// `page_spec` is a 1-based range such as `"1-3,7"` (`None` = all pages).
/// Uses default [`ReplaceTextOptions`]; use
/// [`replace_text_with_options`] for fill colour / font-size override.
pub fn replace_text(
    input: &Path,
    out: &Path,
    rules: &[TextRule],
    page_spec: Option<&str>,
) -> Result<ReplaceReport, EditError> {
    replace_text_with_options(input, out, rules, page_spec, &ReplaceTextOptions::default())
}

/// [`replace_text`] with explicit fill colour, text colour, and an
/// optional font-size override.
///
/// Width fitting uses real Helvetica advances for the drawn
/// replacement against the match's real-width extent: without an
/// override the drawn size is `min(original, fits-match)`, and a
/// replacement still wider than the match at [`MIN_FONT_SIZE`]
/// points is reported in `overflowed` and left untouched.
pub fn replace_text_with_options(
    input: &Path,
    out: &Path,
    rules: &[TextRule],
    page_spec: Option<&str>,
    options: &ReplaceTextOptions,
) -> Result<ReplaceReport, EditError> {
    if rules.is_empty() {
        return Err(EditError::InvalidTextRule {
            reason: "at least one rule is required".to_string(),
        });
    }
    for rule in rules {
        if rule.find.is_empty() {
            return Err(EditError::InvalidTextRule {
                reason: "rule find text must not be empty".to_string(),
            });
        }
        // The replacement is drawn with a base-14 WinAnsi font: a char
        // with no WinAnsi byte would silently render as '?', so reject
        // it here (shared mapping with the stamp path) before any work.
        for c in rule.replace.chars() {
            if winansi_byte(c).is_none() {
                return Err(EditError::InvalidTextRule {
                    reason: format!(
                        "replacement text contains character '{c}' (U+{:04X}) which has \
                         no WinAnsiEncoding representation; drawn text would lose it",
                        c as u32
                    ),
                });
            }
        }
    }
    if let Some(size) = options.font_size {
        if !size.is_finite() || size <= 0.0 {
            return Err(EditError::InvalidTextRule {
                reason: format!("font-size override must be a positive finite number, got {size}"),
            });
        }
    }
    let fill = validate_color_named(options.fill, "fill")?;
    let text_color = validate_color_named(options.text_color, "text colour")?;

    let bytes = std::fs::read(input).map_err(|source| EditError::Io {
        path: input.to_path_buf(),
        source,
    })?;
    // Load first: an encrypted input is a hollow shell with no pages,
    // and extraction would mislabel it "no pages found" instead of the
    // typed decrypt-first error `load` returns.
    let mut doc = load(input)?;
    let total = doc.get_pages().len();
    if total == 0 {
        return Err(EditError::NoPages {
            path: input.to_path_buf(),
        });
    }
    let selected = match page_spec {
        Some(spec) => parse_page_range(spec, total)?,
        None => (1..=total).collect(),
    };
    // Materialise inherited page attrs (MediaBox/CropBox/Resources) on
    // the selected pages, then extract from the serialised document:
    // core extraction reads the page's own MediaBox/Resources only, so
    // an inherited box would otherwise flip spans against the Letter
    // fallback while painting below used the true box (D18). Falling
    // back to the original bytes keeps extraction working if the
    // in-memory serialisation ever fails.
    for &page_no in &selected {
        if let Some(page_id) = doc.get_pages().get(&(page_no as u32)).copied() {
            materialise_inherited_page_attrs(&mut doc, page_id);
        }
    }
    let extraction_bytes = {
        let mut buf = Vec::new();
        match doc.save_to(&mut buf) {
            Ok(()) if !buf.is_empty() => buf,
            _ => bytes,
        }
    };
    let pages = extract_selected_pages(&doc, &extraction_bytes, &selected, input)?;

    let mut collect_out = CollectOut::default();
    for (&page_no, page) in selected.iter().zip(&pages) {
        // Effective box [x0, y0, x1, y1] in PDF user space. Core spans
        // are relative to (x0, top=y1): tl_x = pdf_x - x0 and
        // tl_y = top - pdf_y, so converting back adds x0 / uses top.
        let page_box_arr = doc
            .get_pages()
            .get(&(page_no as u32))
            .map(|&page_id| page_box(&doc, page_id))
            .unwrap_or([0.0, 0.0, f64::from(page.width), f64::from(page.height)]);
        // Real `/Widths` advances keyed by `/BaseFont` (core span
        // `font_name`), so the auto-fit / explicit-size decisions in
        // collect use the SAME widths the paint rectangle is built
        // from at blanking time — not the generic family table.
        let widths_by_base_font = doc
            .get_pages()
            .get(&(page_no as u32))
            .and_then(|&page_id| doc.get_dictionary(page_id).ok())
            .and_then(|dict| dict.get(b"Resources").ok().cloned())
            .map(|resources| font_widths_by_base_font(&doc, &resources))
            .unwrap_or_default();
        for rule in rules {
            collect_page_candidates(
                page_no,
                page,
                page_box_arr,
                &widths_by_base_font,
                rule,
                options,
                &mut collect_out,
            );
        }
    }
    let CollectOut {
        mut candidates,
        mut overflowed,
        mut skipped,
    } = collect_out;

    // Blank the originals in the content streams; candidates whose
    // operator cannot be located (or whose text matrix is not the
    // horizontal identity) become skipped (never painted over a
    // still-searchable original). Blanking also records each
    // claimed hit's real-width paint placement on the candidate.
    let outcomes = blank_candidates(&mut doc, input, &mut candidates)?;
    let mut replaced: Vec<Replacement> = Vec::new();
    let mut paint_by_page: HashMap<usize, Vec<&Candidate>> = HashMap::new();
    for (candidate, outcome) in candidates.iter().zip(outcomes.iter()) {
        // Report bbox: the operator-true placement when blanking
        // recorded one (real-width x-extent at the candidate's
        // y-extent), else the collect-time estimate.
        let bbox = match candidate.paint_origin_pdf {
            Some((paint_x, _)) if candidate.paint_width_pt > 0.0 => {
                let box_x0 = doc
                    .get_pages()
                    .get(&(candidate.page as u32))
                    .map(|&page_id| page_box(&doc, page_id)[0])
                    .unwrap_or(0.0);
                [
                    paint_x - box_x0,
                    candidate.bbox_tl[1],
                    paint_x + candidate.paint_width_pt - box_x0,
                    candidate.bbox_tl[3],
                ]
            }
            _ => candidate.bbox_tl,
        };
        if *outcome == BlankOutcome::Blanked {
            replaced.push(Replacement {
                page: candidate.page,
                bbox,
                find: candidate.find.clone(),
                replace: candidate.replace.clone(),
                font_size: candidate.font_size,
            });
            paint_by_page
                .entry(candidate.page)
                .or_default()
                .push(candidate);
        } else if *outcome == BlankOutcome::Overflowed {
            // The real-width rect (recorded at blanking) is too
            // narrow for the replacement at the chosen size; the
            // original was left untouched (never blanked).
            overflowed.push(OverflowedReplacement {
                page: candidate.page,
                bbox,
                find: candidate.find.clone(),
                replace: candidate.replace.clone(),
                required_width: text_width(&candidate.replace, candidate.font_size),
                font_size: candidate.font_size,
            });
        } else {
            let reason = match outcome {
                BlankOutcome::Rotated => {
                    "match is in a rotated or vertical text run \
                     (non-horizontal text matrix); bbox replacement would be wrong"
                }
                BlankOutcome::Ambiguous => {
                    "ambiguous match: two or more unclaimed occurrences are \
                     equally near the bbox; left untouched instead of guessing"
                }
                BlankOutcome::InForm => {
                    "match lives inside a Form XObject (Do) which page \
                     content editing cannot blank; left untouched \
                     instead of painting over page text"
                }
                BlankOutcome::InlineImage => {
                    "content stream contains an inline image (BI ... EI) that \
                     cannot be round-tripped safely; replacement skipped and \
                     the stream left untouched"
                }
                _ => {
                    "could not locate matching text-showing operator in the content \
                      stream (unsupported font encoding or layout); left untouched"
                }
            };
            skipped.push(SkippedReplacement {
                page: candidate.page,
                bbox: Some(candidate.bbox_tl),
                find: candidate.find.clone(),
                replace: candidate.replace.clone(),
                reason: reason.to_string(),
            });
        }
    }

    if !paint_by_page.is_empty() {
        // One shared base-14 Helvetica font object for all drawn text.
        let mut font_dict = Dictionary::new();
        font_dict.set("Type", Object::Name(b"Font".to_vec()));
        font_dict.set("Subtype", Object::Name(b"Type1".to_vec()));
        font_dict.set("BaseFont", Object::Name(b"Helvetica".to_vec()));
        font_dict.set("Encoding", Object::Name(b"WinAnsiEncoding".to_vec()));
        let font_id = doc.add_object(Object::Dictionary(font_dict));

        for &page_no in &selected {
            let Some(page_candidates) = paint_by_page.get(&page_no) else {
                continue;
            };
            let page_id = doc.get_pages().get(&(page_no as u32)).copied().ok_or(
                EditError::PageRangeOutOfRange {
                    token: page_no.to_string(),
                    page_count: total,
                },
            )?;
            let page_box_arr = page_box(&doc, page_id);
            let box_x0 = page_box_arr[0];
            let mut content: Vec<u8> = Vec::new();
            for candidate in page_candidates {
                let [x0, y0, x1, y1] = candidate.bbox_tl;
                // Placement from the matched operator's own origin
                // plus its real prefix advance (recorded at blanking
                // time); the estimate-based bbox is only a fallback.
                let (rect_x, rect_w, baseline_y) = match candidate.paint_origin_pdf {
                    Some((paint_x, paint_y)) => (paint_x, candidate.paint_width_pt, paint_y),
                    None => (box_x0 + x0, x1 - x0, candidate.baseline_pdf_y),
                };
                // tl coords are relative to the box origin/top; PDF
                // user space adds x0 and measures up from box_top.
                // The rect spans baseline..baseline+height in PDF
                // space (rect_y == baseline_y == box_top - y1).
                let rect_y = baseline_y;
                let rect_h = y1 - y0;
                content.extend_from_slice(
                    format!(
                        "q {} {} {} rg {} {} {} {} re f Q\n",
                        fmt_num(f64::from(fill[0])),
                        fmt_num(f64::from(fill[1])),
                        fmt_num(f64::from(fill[2])),
                        fmt_num(rect_x),
                        fmt_num(rect_y),
                        fmt_num(rect_w),
                        fmt_num(rect_h),
                    )
                    .as_bytes(),
                );
                if !candidate.replace.is_empty() {
                    let mut text_op = format!(
                        "q {} {} {} rg BT /{} {} Tf 1 0 0 1 {} {} Tm (",
                        fmt_num(f64::from(text_color[0])),
                        fmt_num(f64::from(text_color[1])),
                        fmt_num(f64::from(text_color[2])),
                        String::from_utf8_lossy(REPLACE_FONT_NAME),
                        fmt_num(candidate.font_size),
                        fmt_num(rect_x),
                        fmt_num(baseline_y),
                    )
                    .into_bytes();
                    text_op
                        .extend_from_slice(&escape_pdf_literal(&winansi_bytes(&candidate.replace)));
                    text_op.extend_from_slice(b") Tj ET Q\n");
                    content.extend_from_slice(&text_op);
                }
            }
            add_page_resource(
                &mut doc,
                page_id,
                "Font",
                REPLACE_FONT_NAME,
                Object::Reference(font_id),
            );
            add_page_content(&mut doc, page_id, content, false)?;
        }
    }

    save(&mut doc, out)?;
    Ok(ReplaceReport {
        output: out.to_path_buf(),
        replaced,
        overflowed,
        skipped,
    })
}

/// Collect candidates / overflowed / skipped for one rule on one page.
fn collect_page_candidates(
    page_no: usize,
    page: &razorpdf_core::RawPageElements,
    page_box_arr: [f64; 4],
    widths_by_base_font: &HashMap<String, FontWidths>,
    rule: &TextRule,
    options: &ReplaceTextOptions,
    out: &mut CollectOut,
) {
    let CollectOut {
        candidates,
        overflowed,
        skipped,
    } = out;
    let box_top = page_box_arr[3];
    for span in &page.spans {
        let hits = occurrences(span.text.as_bytes(), rule.find.as_bytes());
        for start in hits {
            let bbox = [
                f64::from(span.bbox.x0),
                f64::from(span.bbox.y0),
                f64::from(span.bbox.x1),
                f64::from(span.bbox.y1),
            ];
            let width = bbox[2] - bbox[0];
            let height = bbox[3] - bbox[1];
            let orig_size = f64::from(span.font_size);
            // Rotated/vertical guard: a tall, narrow multi-char span.
            if span.text.chars().count() >= 2 && height > width * 1.5 && width <= orig_size * 1.6 {
                skipped.push(SkippedReplacement {
                    page: page_no,
                    bbox: Some(bbox),
                    find: rule.find.clone(),
                    replace: rule.replace.clone(),
                    reason: "match is in a rotated or vertical text run; \
                             bbox replacement would be wrong"
                        .to_string(),
                });
                continue;
            }
            if !(orig_size.is_finite() && orig_size > 0.0) {
                skipped.push(SkippedReplacement {
                    page: page_no,
                    bbox: Some(bbox),
                    find: rule.find.clone(),
                    replace: rule.replace.clone(),
                    reason: "span has no usable font size".to_string(),
                });
                continue;
            }
            // Sub-bbox from the span font's real advances (its own
            // `/Widths` when present, else the per-face base-14 AFM table)
            // for the text before/inside the match: the same widths
            // blanking builds the paint rect from, so the auto-fit /
            // explicit-size decision below agrees with the rect the
            // replacement is actually painted into. (Core's span
            // width itself is a 0.55em estimate; the exact operator
            // placement is recomputed at blanking time, and
            // `blank_candidates` re-checks the fit against it.)
            let span_len = span.text.len().max(1) as f64;
            let face = base14_face_of(&span.font_name);
            let span_widths = widths_by_base_font.get(&span.font_name);
            // Fallback (font not in the page resources map) uses
            // the same built-in-encoding widths `font_widths_for_dict`
            // would produce for a no-/Encoding dict of this face.
            let fallback_widths = builtin_widths(face, builtin_encoding_of(&span.font_name));
            let byte_width = |b: u8| match span_widths {
                Some(widths) => widths[usize::from(b)],
                None => fallback_widths[usize::from(b)],
            };
            let prefix_width = span.text.get(..start).map(|prefix| {
                winansi_bytes(prefix)
                    .iter()
                    .map(|&b| byte_width(b))
                    .sum::<f64>()
                    * orig_size
                    / 1000.0
            });
            let match_width = winansi_bytes(&rule.find)
                .iter()
                .map(|&b| byte_width(b))
                .sum::<f64>()
                * orig_size
                / 1000.0;
            let sub = match prefix_width {
                Some(pw) => [bbox[0] + pw, bbox[1], bbox[0] + pw + match_width, bbox[3]],
                None => [
                    bbox[0] + (start as f64 / span_len) * width,
                    bbox[1],
                    bbox[0] + ((start + rule.find.len()) as f64 / span_len) * width,
                    bbox[3],
                ],
            };
            let sub_width = sub[2] - sub[0];
            let chosen = match options.font_size {
                Some(size) => {
                    if text_width(&rule.replace, size) > sub_width + 0.5 {
                        overflowed.push(OverflowedReplacement {
                            page: page_no,
                            bbox: sub,
                            find: rule.find.clone(),
                            replace: rule.replace.clone(),
                            required_width: text_width(&rule.replace, size),
                            font_size: size,
                        });
                        continue;
                    }
                    size
                }
                None => {
                    if rule.replace.is_empty() {
                        orig_size
                    } else {
                        let repl_thousandths =
                            removed_width_thousandths(&winansi_bytes(&rule.replace));
                        let fit = if repl_thousandths > 0.0 {
                            sub_width * 1000.0 / repl_thousandths
                        } else {
                            orig_size
                        };
                        let size = orig_size.min(fit);
                        if size < MIN_FONT_SIZE {
                            overflowed.push(OverflowedReplacement {
                                page: page_no,
                                bbox: sub,
                                find: rule.find.clone(),
                                replace: rule.replace.clone(),
                                required_width: text_width(&rule.replace, MIN_FONT_SIZE),
                                font_size: MIN_FONT_SIZE,
                            });
                            continue;
                        }
                        size
                    }
                }
            };
            candidates.push(Candidate {
                page: page_no,
                bbox_tl: sub,
                find: rule.find.clone(),
                find_bytes: winansi_bytes(&rule.find),
                replace: rule.replace.clone(),
                font_size: chosen,
                orig_font_size: orig_size,
                explicit_size: options.font_size.is_some(),
                // Core span bboxes start at the baseline: y1 (top-left
                // origin, relative to the box top) is exactly the
                // baseline, so PDF baseline y = box_top - y1. Using the
                // box height here instead would land ~box_y0 low on
                // pages whose MediaBox origin is not (0, 0).
                baseline_pdf_y: box_top - bbox[3],
                paint_origin_pdf: None,
                paint_width_pt: 0.0,
            });
        }
    }

    // Multi-span guard: occurrences in the concatenation of adjacent
    // same-line spans that no single span contains.
    let mut group_start = 0usize;
    while group_start < page.spans.len() {
        let mut group_end = group_start + 1;
        while group_end < page.spans.len() {
            let prev = &page.spans[group_end - 1];
            let next = &page.spans[group_end];
            let prev_cy = (f64::from(prev.bbox.y0) + f64::from(prev.bbox.y1)) / 2.0;
            let next_cy = (f64::from(next.bbox.y0) + f64::from(next.bbox.y1)) / 2.0;
            let line_tol = 0.6 * f64::from(prev.font_size).max(f64::from(next.font_size));
            let gap = f64::from(next.bbox.x0) - f64::from(prev.bbox.x1);
            let gap_tol = 1.5 * f64::from(prev.font_size).max(f64::from(next.font_size));
            if (prev_cy - next_cy).abs() <= line_tol && gap >= -1.0 && gap <= gap_tol {
                group_end += 1;
            } else {
                break;
            }
        }
        if group_end - group_start >= 2 {
            let group = &page.spans[group_start..group_end];
            let concat: String = group.iter().map(|s| s.text.as_str()).collect();
            let in_concat = occurrences(concat.as_bytes(), rule.find.as_bytes()).len();
            let in_single: usize = group
                .iter()
                .map(|s| occurrences(s.text.as_bytes(), rule.find.as_bytes()).len())
                .sum();
            if in_concat > in_single {
                let bbox = [
                    group
                        .iter()
                        .map(|s| f64::from(s.bbox.x0))
                        .fold(f64::INFINITY, f64::min),
                    group
                        .iter()
                        .map(|s| f64::from(s.bbox.y0))
                        .fold(f64::INFINITY, f64::min),
                    group
                        .iter()
                        .map(|s| f64::from(s.bbox.x1))
                        .fold(f64::NEG_INFINITY, f64::max),
                    group
                        .iter()
                        .map(|s| f64::from(s.bbox.y1))
                        .fold(f64::NEG_INFINITY, f64::max),
                ];
                for _ in 0..(in_concat - in_single) {
                    skipped.push(SkippedReplacement {
                        page: page_no,
                        bbox: Some(bbox),
                        find: rule.find.clone(),
                        replace: rule.replace.clone(),
                        reason: "match spans multiple text spans; \
                                 bbox replacement would be ambiguous"
                            .to_string(),
                    });
                }
            }
        }
        group_start = group_end;
    }
}

// ---------------------------------------------------------------------------
// Content-stream blanking
// ---------------------------------------------------------------------------

type Matrix = [f64; 6];
const IDENTITY: Matrix = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];

fn apply(m: &Matrix, x: f64, y: f64) -> (f64, f64) {
    (m[0] * x + m[2] * y + m[4], m[1] * x + m[3] * y + m[5])
}

/// `CTM' = M × CTM` (row-vector multiply, mirroring core extraction).
fn concat(ctm: &Matrix, m: &Matrix) -> Matrix {
    [
        m[0] * ctm[0] + m[1] * ctm[2],
        m[0] * ctm[1] + m[1] * ctm[3],
        m[2] * ctm[0] + m[3] * ctm[2],
        m[2] * ctm[1] + m[3] * ctm[3],
        m[4] * ctm[0] + m[5] * ctm[2] + ctm[4],
        m[4] * ctm[1] + m[5] * ctm[3] + ctm[5],
    ]
}

fn translate(tx: f64, ty: f64) -> Matrix {
    [1.0, 0.0, 0.0, 1.0, tx, ty]
}

fn num(obj: &Object) -> f64 {
    match obj {
        Object::Integer(v) => *v as f64,
        Object::Real(v) => f64::from(*v),
        _ => 0.0,
    }
}

/// One text-showing operation found during the scan.
struct ShownText {
    stream: usize,
    op_index: usize,
    /// Concatenated shown bytes (TJ parts joined).
    bytes: Vec<u8>,
    origin: (f64, f64),
    font_size: f64,
    /// Linear part `[a b c d]` of the effective text matrix
    /// (`CTM ∘ Tm`): axis-aligned (possibly scaled) exactly for
    /// ordinary horizontal text.
    linear: [f64; 4],
    /// True when the operator lives inside a Form XObject invoked
    /// with `Do` (never blanked via the page streams).
    in_form: bool,
    /// Per-byte advance widths (1000ths of an em) of the font in
    /// effect at this operator (`/Widths` when present, else the
    /// per-face base-14 AFM table).
    widths: FontWidths,
    /// Character spacing (`Tc`) and word spacing (`Tw`) in effect,
    /// in text-space points.
    char_space: f64,
    word_space: f64,
    /// Horizontal scaling (`Tz`) in effect, as a factor (1.0 = 100%).
    /// Viewer advances multiply the whole per-glyph advance
    /// (glyph width plus `Tc`/`Tw`, and `TJ` displacements) by it.
    horiz_scale: f64,
    /// `TJ` number displacements in show order: (byte offset in
    /// `bytes`, text-space displacement in points). The offset is
    /// the position between bytes where the number occurs.
    tj: Vec<(usize, f64)>,
}

/// Whether an effective text-matrix linear part is horizontal:
/// axis-aligned with POSITIVE scales. Positive scaling (`12 0 0 12`
/// with the font size baked into the matrix, a common producer idiom)
/// is fine — glyphs still run left-to-right along the baseline and
/// the bbox replacement maps correctly. Any rotation (45°/90°…),
/// mirroring or 180° turn (negative scales) is not.
fn is_horizontal_linear(linear: &[f64; 4]) -> bool {
    let [a, b, c, d] = *linear;
    if !(a.is_finite() && b.is_finite() && c.is_finite() && d.is_finite()) {
        return false;
    }
    let scale = a.abs().max(d.abs()).max(1.0);
    a > 0.0 && d > 0.0 && b.abs() <= 1e-4 * scale && c.abs() <= 1e-4 * scale
}

/// Content-stream ids of a page in order (inline streams materialised).
///
/// The page's `/Contents` value is flattened with the shared bounded
/// expander ([`expand_content_refs`]): indirect references to arrays
/// — nested included — are spliced, so a page whose `/Contents` is
/// `9 0 R` → `[10 0 R 11 0 R]` yields both stream ids instead of
/// treating the array id as a stream (which made every match on such
/// a page skip as "unsupported font encoding or layout"). Exceeding
/// the expansion budget surfaces the typed
/// [`EditError::ContentExpansionTooLarge`] instead of silently
/// editing nothing.
fn page_stream_ids(
    doc: &mut lopdf::Document,
    page_id: ObjectId,
) -> Result<Vec<ObjectId>, EditError> {
    let contents = match doc.get_dictionary(page_id) {
        Ok(dict) => dict.get(b"Contents").ok().cloned(),
        Err(_) => None,
    };
    let Some(contents) = contents else {
        return Ok(Vec::new());
    };
    // A lone inline stream object is materialised by the expander;
    // keep the page dictionary pointing at the new object.
    let inline_single = matches!(contents, Object::Stream(_));
    let mut refs: Vec<Object> = Vec::new();
    let mut remaining = MAX_EXPANDED_CONTENT_REFS;
    expand_content_refs(
        doc,
        &contents,
        &mut refs,
        0,
        &mut remaining,
        MAX_EXPANDED_CONTENT_REFS,
    )?;
    let mut ids = Vec::with_capacity(refs.len());
    for reference in refs {
        if let Ok(id) = reference.as_reference() {
            ids.push(id);
        }
    }
    if inline_single {
        if let Some(id) = ids.first().copied() {
            if let Ok(dict) = doc.get_dictionary_mut(page_id) {
                dict.set("Contents", Object::Reference(id));
            }
        }
    }
    Ok(ids)
}

/// Whether any page other than `exclude_page` draws `stream_id`
/// through its `/Contents` (directly, via a contents array, or via
/// an indirect/shared contents array — [`page_stream_ids`] flattens
/// all three).
fn stream_shared_with_other_page(
    doc: &mut lopdf::Document,
    exclude_page: ObjectId,
    stream_id: ObjectId,
) -> Result<bool, EditError> {
    let other_pages: Vec<ObjectId> = doc.get_pages().values().copied().collect();
    for page_id in other_pages {
        if page_id == exclude_page {
            continue;
        }
        // An UNSELECTED page's broken/cyclic /Contents must not
        // fail this page's edit (0.4.7): its contents are never
        // validated here, only consulted for sharing. But if they
        // cannot be expanded we cannot prove the stream is NOT
        // shared through that page, so fail CLOSED: treat errors
        // as sharing and clone (rewriting in place could delete
        // text from a page this edit never selected). (The
        // selected page's own contents still error in
        // `page_stream_ids` at its call site.)
        match page_stream_ids(doc, page_id) {
            Ok(ids) => {
                if ids.contains(&stream_id) {
                    return Ok(true);
                }
            }
            Err(_) => return Ok(true),
        }
    }
    Ok(false)
}

/// Point `page_id`'s `/Contents` at `stream_ids` verbatim (a
/// single reference, or an array in list order), leaving any
/// original stream objects untouched for other pages still
/// referencing them. Callers pass the LIVE current list — updated
/// by position at each cloned stream — never a stale snapshot:
/// rebuilding from a snapshot taken before the write loop would
/// reset slots cloned earlier in the same page to their original
/// stream ids (and, for a repeated stream id, by-id mapping
/// cannot tell the touched position from an untouched one).
fn rewire_page_contents(doc: &mut lopdf::Document, page_id: ObjectId, stream_ids: &[ObjectId]) {
    let contents = if stream_ids.len() == 1 {
        Object::Reference(stream_ids[0])
    } else {
        Object::Array(stream_ids.iter().map(|&id| Object::Reference(id)).collect())
    };
    if let Ok(dict) = doc.get_dictionary_mut(page_id) {
        dict.set("Contents", contents);
    }
}

/// Outcome of blanking one candidate against the content streams.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlankOutcome {
    /// Original blanked; the replacement may be painted.
    Blanked,
    /// No matching text-showing operator located; left untouched.
    NotLocated,
    /// Located, but its effective text matrix is rotated/vertical/
    /// mirrored (non-horizontal); left untouched.
    Rotated,
    /// Two or more unclaimed hits are equally near the bbox; left
    /// untouched instead of guessing which occurrence was meant.
    Ambiguous,
    /// The hit's content stream cannot be round-tripped safely
    /// (strict decode failed, or it contains an inline image `BI`
    /// which lopdf cannot re-encode); left untouched.
    InlineImage,
    /// The candidate's own occurrence lives inside a Form XObject
    /// (`Do`); page-stream blanking cannot reach it, so it is
    /// refused rather than painting over a page operator.
    InForm,
    /// Located and horizontal, but the replacement at the chosen
    /// size is wider than the match's real-width advance; left
    /// untouched (never blanked) and reported overflowed.
    Overflowed,
}

/// Two hits whose distances to the candidate baseline start differ by
/// at most this many points are effectively equidistant: guessing
/// between them would risk blanking the wrong occurrence.
const AMBIGUITY_EPS_PT: f64 = 0.5;

/// Blank every candidate in the content streams; returns a
/// per-candidate [`BlankOutcome`] (same order as `candidates`).
fn blank_candidates(
    doc: &mut lopdf::Document,
    input: &Path,
    candidates: &mut [Candidate],
) -> Result<Vec<BlankOutcome>, EditError> {
    let mut outcomes = vec![BlankOutcome::NotLocated; candidates.len()];
    if candidates.is_empty() {
        return Ok(outcomes);
    }
    // Group candidate indices by page.
    let mut by_page: HashMap<usize, Vec<usize>> = HashMap::new();
    for (i, c) in candidates.iter().enumerate() {
        by_page.entry(c.page).or_default().push(i);
    }
    // Originals cloned away from (see the clone branch below):
    // pruned after every page is processed if no page still
    // references them, so edited-away text cannot survive in
    // the saved file as an unreachable object.
    let mut cloned_originals: Vec<ObjectId> = Vec::new();
    for (page_no, indices) in &by_page {
        let Some(page_id) = doc.get_pages().get(&(*page_no as u32)).copied() else {
            continue;
        };
        materialise_inherited_page_attrs(doc, page_id);
        let box_arr = page_box(doc, page_id);
        let stream_ids = page_stream_ids(doc, page_id)?;
        // Decode all streams STRICTLY (`Content::decode` silently
        // truncates at the first operator it cannot parse, so a
        // re-encoded stream would lose the rest of the page) and flag
        // streams that cannot round-trip: strict-decode failures and
        // streams containing inline images. lopdf parses `BI` either
        // as a bare operator (filtered/unknown data dropped) or with
        // a stream operand (unfiltered), and `Content::encode`
        // writes both forms corruptly. Such streams are never
        // re-encoded; hits inside them are skipped. An ordinary
        // decode/decompress failure keeps that skip behaviour, but
        // a lopdf PANIC over crafted bytes (N8: `BI` with no
        // colour-space key unwraps inside lopdf) is surfaced
        // as a typed parse error via the crate's guarded decode —
        // never propagated as a process panic.
        let mut contents: Vec<Content> = Vec::with_capacity(stream_ids.len());
        let mut stream_unsafe: Vec<bool> = Vec::with_capacity(stream_ids.len());
        for id in &stream_ids {
            let decoded = match doc.get_object(*id) {
                Ok(Object::Stream(s)) => match decode_stream_guarded(s) {
                    Ok(content) => Some(content),
                    Err(ContentDecodeFailure::Error(_)) => None,
                    Err(failure) => {
                        return Err(EditError::Parse {
                            path: input.to_path_buf(),
                            source: failure.into_lopdf(),
                        });
                    }
                },
                _ => None,
            };
            let unsafe_stream = match &decoded {
                None => true,
                Some(content) => content.operations.iter().any(|op| op.operator == "BI"),
            };
            stream_unsafe.push(unsafe_stream);
            contents.push(decoded.unwrap_or(Content {
                operations: Vec::new(),
            }));
        }
        let page_resources = doc
            .get_dictionary(page_id)
            .and_then(|dict| dict.get(b"Resources"))
            .ok()
            .cloned();
        let mut shown = Vec::new();
        let mut form_budget = MAX_FORM_EXPANSIONS;
        scan_shown_text(
            doc,
            &contents,
            page_resources.as_ref(),
            &mut shown,
            &mut form_budget,
        )
        .map_err(|failure| EditError::Parse {
            path: input.to_path_buf(),
            source: failure.into_lopdf(),
        })?;
        // Ranges to blank per (stream, op_index), plus the claim list:
        // (stream, op_index, byte range) already taken by an earlier
        // candidate on this page. A hit range may be blanked by
        // exactly one candidate — the nearest unclaimed one wins.
        let mut blanks: HashMap<(usize, usize), Vec<(usize, usize)>> = HashMap::new();
        let mut claimed: Vec<(usize, usize, (usize, usize))> = Vec::new();
        for &idx in indices {
            // Scope the immutable candidate borrow so the recorded
            // paint placement can be written back afterwards.
            let mut placement: Option<((f64, f64), f64)> = None;
            let mut refit_size: Option<f64> = None;
            {
                let candidate = &candidates[idx];
                let hits = locate_hits(candidate, &shown, &box_arr, &claimed);
                let Some(first) = hits.first() else {
                    continue;
                };
                let hit = &shown[first.shown_index];
                if hit.in_form {
                    // The candidate's own occurrence lives in a Form
                    // XObject: corrupting this candidate by claiming
                    // a page operator (and painting over the form
                    // text, which stays extractable) is exactly the
                    // defect being refused here.
                    outcomes[idx] = BlankOutcome::InForm;
                    continue;
                }
                if hits.len() > 1 && hits[1].distance - first.distance <= AMBIGUITY_EPS_PT {
                    outcomes[idx] = BlankOutcome::Ambiguous;
                    continue;
                }
                if stream_unsafe[hit.stream] {
                    outcomes[idx] = BlankOutcome::InlineImage;
                    continue;
                }
                if is_horizontal_linear(&hit.linear) {
                    let (origin, width_pt) = hit_paint_placement(hit, first.range);
                    placement = Some((origin, width_pt));
                    // Refit safeguard against the authoritative
                    // real-width rect BEFORE claiming/blanking: the
                    // collect-time fit may still disagree with this
                    // operator's widths (Tc/Tw/TJ advances, or two
                    // same-name fonts with different `/Widths`).
                    // Painted width must never exceed the rect.
                    let painted_pt = text_width(&candidate.replace, candidate.font_size);
                    let mut overflowed = false;
                    if painted_pt > 0.0 && painted_pt > width_pt + 0.5 {
                        if candidate.explicit_size {
                            overflowed = true;
                        } else {
                            let repl_thousandths =
                                removed_width_thousandths(&winansi_bytes(&candidate.replace));
                            let fit = if repl_thousandths > 0.0 {
                                width_pt * 1000.0 / repl_thousandths
                            } else {
                                candidate.orig_font_size
                            };
                            let size = candidate.orig_font_size.min(fit);
                            if size < MIN_FONT_SIZE {
                                refit_size = Some(MIN_FONT_SIZE);
                                overflowed = true;
                            } else {
                                refit_size = Some(size);
                            }
                        }
                    }
                    if overflowed {
                        outcomes[idx] = BlankOutcome::Overflowed;
                    } else {
                        claimed.push((hit.stream, hit.op_index, first.range));
                        blanks
                            .entry((hit.stream, hit.op_index))
                            .or_default()
                            .push(first.range);
                        outcomes[idx] = BlankOutcome::Blanked;
                    }
                } else {
                    // Rotated/vertical/mirrored run: blanking and painting
                    // horizontally would corrupt it — skip.
                    outcomes[idx] = BlankOutcome::Rotated;
                }
            }
            if let Some((origin, width_pt)) = placement {
                candidates[idx].paint_origin_pdf = Some(origin);
                candidates[idx].paint_width_pt = width_pt;
            }
            if let Some(size) = refit_size {
                candidates[idx].font_size = size;
            }
        }
        if blanks.is_empty() {
            continue;
        }
        // Live contents list for rewires: starts as the snapshot
        // above and is updated BY POSITION at each cloned stream,
        // so a later clone never resurrects an earlier slot's
        // original id (and a repeated stream id is rewired only
        // at the touched position).
        let mut current_ids = stream_ids.clone();
        for (stream_idx, content) in contents.iter_mut().enumerate() {
            if stream_unsafe[stream_idx] {
                continue;
            }
            let mut new_ops: Vec<Operation> = Vec::with_capacity(content.operations.len());
            let mut touched = false;
            for (op_index, operation) in content.operations.iter().enumerate() {
                match blanks.get(&(stream_idx, op_index)) {
                    Some(ranges) => {
                        // Advance arithmetic for the TJ rewrite uses
                        // the same font widths/Tc/Tw the scan saw at
                        // this operator.
                        let hit = shown.iter().find(|h| {
                            !h.in_form && h.stream == stream_idx && h.op_index == op_index
                        });
                        let (widths, char_space, word_space, font_size) = match hit {
                            Some(h) => (h.widths, h.char_space, h.word_space, h.font_size),
                            None => (helvetica_widths(), 0.0, 0.0, 0.0),
                        };
                        new_ops.extend(transform_showing_op(
                            operation, ranges, &widths, char_space, word_space, font_size,
                        ));
                        touched = true;
                    }
                    None => new_ops.push(operation.clone()),
                }
            }
            if !touched {
                continue;
            }
            content.operations = new_ops;
            let encoded = content.encode().map_err(|source| EditError::Parse {
                path: input.to_path_buf(),
                source,
            })?;
            let stream_id = stream_ids[stream_idx];
            // A stream another page also draws must never be
            // rewritten in place: blanking it would delete text
            // from that unselected page (and misreport a selected
            // second page as untouched). The same applies when
            // THIS page references the stream more than once
            // (`/Contents [E A E]`): rewriting E in place would
            // change every drawing of it on the page, including
            // occurrences this edit did not claim (e.g. a rotated
            // repeat reported skipped). Clone it, write the clone,
            // and rewire only this page/position — the original
            // stays intact for the other page/occurrence, whose
            // own turn (if selected/claimed) clones or rewrites
            // it then. Positions are rewired by index, so a
            // repeated id in `current_ids` rewires only the
            // touched slot.
            let repeated_on_page = stream_ids.iter().filter(|&&id| id == stream_id).count() > 1;
            if repeated_on_page || stream_shared_with_other_page(doc, page_id, stream_id)? {
                if let Ok(Object::Stream(mut cloned)) = doc.get_object(stream_id).cloned() {
                    cloned.set_plain_content(encoded);
                    let _ = cloned.compress();
                    let new_id = doc.add_object(Object::Stream(cloned));
                    current_ids[stream_idx] = new_id;
                    rewire_page_contents(doc, page_id, &current_ids);
                    if !cloned_originals.contains(&stream_id) {
                        cloned_originals.push(stream_id);
                    }
                }
            } else if let Ok(Object::Stream(stream)) = doc.get_object_mut(stream_id) {
                // set_plain_content drops Filter/DecodeParms AND sets
                // Length from the new bytes. (Keeping the old Length
                // was only safe while blanking preserved byte length;
                // the TJ rewrite changes it, and compress() alone
                // leaves Length stale on small streams.)
                stream.set_plain_content(encoded);
                let _ = stream.compress();
            }
        }
    }
    // Prune cloned-away originals that no longer have any
    // referrer (every occurrence/page was edited): lopdf saves
    // every object in the map, reachable or not, so without this
    // the original text would survive verbatim in the output.
    // Reachability is trailer-rooted (`traverse_objects` is
    // cycle-safe), so an original still drawn by an unselected
    // page — its page dict lives under /Pages — is kept.
    if !cloned_originals.is_empty() {
        let referenced = doc.traverse_objects(|_| {});
        for id in cloned_originals {
            if !referenced.contains(&id) {
                doc.objects.remove(&id);
            }
        }
    }
    Ok(outcomes)
}

/// One located occurrence: index into the scanned shown-text list,
/// its concatenated byte range, and its distance (pt) from the
/// candidate's expected baseline-start point.
struct LocatedHit {
    shown_index: usize,
    range: (usize, usize),
    distance: f64,
}

/// Per-byte advance widths (1000ths of an em) for codes 0..=255.
type FontWidths = [f64; 256];

/// Bounds for recursive Form XObject scanning: depth cap plus a
/// total expansion budget per page (a form invoking itself or a
/// wide `Do` tree must terminate, and each level shrinks depth).
const MAX_FORM_EXPANSIONS: usize = 200;
const MAX_FORM_DEPTH: usize = 10;

/// Text-space advance of one shown byte: glyph width at the font
/// size, plus `Tc`, plus `Tw` for a space (single-byte codes only),
/// the whole bracket scaled by the `Tz` factor in effect.
fn byte_advance_text_space(
    byte: u8,
    widths: &FontWidths,
    font_size: f64,
    char_space: f64,
    word_space: f64,
    horiz_scale: f64,
) -> f64 {
    (widths[usize::from(byte)] * font_size / 1000.0
        + char_space
        + if byte == b' ' { word_space } else { 0.0 })
        * horiz_scale
}

/// (prefix, match) advances in text space for `range` of a hit:
/// glyph advances of the bytes before/inside the range plus the
/// `TJ` number displacements at or before the range start (prefix)
/// and strictly inside it (match). A displacement exactly at the
/// range end belongs to the following text, not the match.
fn range_advances(hit: &ShownText, range: (usize, usize)) -> (f64, f64) {
    let end = range.1.min(hit.bytes.len());
    let start = range.0.min(end);
    let mut prefix = 0.0;
    for &b in &hit.bytes[..start] {
        prefix += byte_advance_text_space(
            b,
            &hit.widths,
            hit.font_size,
            hit.char_space,
            hit.word_space,
            hit.horiz_scale,
        );
    }
    let mut matched = 0.0;
    for &b in &hit.bytes[start..end] {
        matched += byte_advance_text_space(
            b,
            &hit.widths,
            hit.font_size,
            hit.char_space,
            hit.word_space,
            hit.horiz_scale,
        );
    }
    for &(offset, displacement) in &hit.tj {
        if offset <= start {
            prefix += displacement;
        } else if offset < end {
            matched += displacement;
        }
    }
    (prefix, matched)
}

/// Real-width paint placement for a claimed hit: PDF-space match
/// start (operator origin advanced by the real prefix) and the
/// match's real advance width in points.
fn hit_paint_placement(hit: &ShownText, range: (usize, usize)) -> ((f64, f64), f64) {
    let (prefix, matched) = range_advances(hit, range);
    let origin = (
        hit.origin.0 + hit.linear[0] * prefix,
        hit.origin.1 + hit.linear[1] * prefix,
    );
    let width_pt = hit.linear[0].hypot(hit.linear[1]) * matched;
    (origin, width_pt)
}

/// Find every shown-text occurrence matching a candidate, nearest
/// first. Horizontal hits (page or form) are accepted only when
/// their baseline matches the candidate baseline within a small
/// fraction of the original font size — a neighbouring line's
/// occurrence (one leading away) is never accepted, however near
/// in x. The x window stays generous because the candidate bbox
/// comes from core's 0.55em estimate while `approx_x` uses real
/// widths; the slack grows with the prefix length (bounded by the
/// per-character estimate error plus `Tc`/`Tw` effects), and the
/// nearest-distance ordering plus the ambiguity guard do the
/// discrimination. Non-horizontal hits are also returned (within
/// the old bbox window) so the caller can classify them rotated.
fn locate_hits(
    candidate: &Candidate,
    shown: &[ShownText],
    box_arr: &[f64; 4],
    claimed: &[(usize, usize, (usize, usize))],
) -> Vec<LocatedHit> {
    let [x0, y0, x1, y1] = candidate.bbox_tl;
    // Candidate bbox in PDF user space: add the box x-origin, measure
    // y up from the box top.
    let (px0, px1) = (box_arr[0] + x0, box_arr[0] + x1);
    let (ry_low, ry_high) = (box_arr[3] - y1, box_arr[3] - y0);
    let orig_size = if candidate.orig_font_size > 0.0 {
        candidate.orig_font_size
    } else {
        candidate.font_size
    };
    let tol_y = (0.35 * orig_size).max(1.0);
    let tol_box = orig_size.max(2.0) + 2.0;
    let mut hits = Vec::new();
    for (shown_index, hit) in shown.iter().enumerate() {
        for start in occurrences(&hit.bytes, &candidate.find_bytes) {
            let range = (start, start + candidate.find_bytes.len());
            let overlaps_claim = !hit.in_form
                && claimed.iter().any(|&(stream, op_index, (cs, ce))| {
                    stream == hit.stream && op_index == hit.op_index && range.0 < ce && cs < range.1
                });
            if overlaps_claim {
                continue;
            }
            // Real-width advance along the run's own baseline
            // direction (TJ numbers and Tc/Tw included) so a
            // rotated hit is still located, then classified by its
            // text matrix, instead of missing the test entirely.
            let (prefix_advance, _) = range_advances(hit, range);
            let approx_x = hit.origin.0 + hit.linear[0] * prefix_advance;
            let approx_y = hit.origin.1 + hit.linear[1] * prefix_advance;
            let x_tol = 2.0 * orig_size
                + start as f64 * (0.5 * orig_size + hit.char_space.abs() + hit.word_space.abs());
            let horizontal = is_horizontal_linear(&hit.linear);
            let tight = horizontal
                && (approx_y - ry_low).abs() <= tol_y
                && approx_x >= px0 - x_tol
                && approx_x <= px1 + x_tol;
            let rotated_fallback = !horizontal
                && approx_x >= px0 - tol_box
                && approx_x <= px1 + tol_box
                && approx_y >= ry_low - tol_box
                && approx_y <= ry_high + tol_box;
            if tight || rotated_fallback {
                // Distance to the expected baseline-start point
                // (bbox x0, baseline y): the correct occurrence sits
                // ~0 away (modulo estimate error in x), a form or
                // neighbouring occurrence farther.
                let distance = (approx_x - px0).hypot(approx_y - ry_low);
                hits.push(LocatedHit {
                    shown_index,
                    range,
                    distance,
                });
            }
        }
    }
    hits.sort_by(|a, b| {
        a.distance
            .partial_cmp(&b.distance)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    hits
}

/// Per-face base-14 advance widths keyed by WinAnsiEncoding code
/// (0..=255, thousandths of an em), taken from the URW base-35 AFM
/// CharMetrics by GLYPH NAME: for WinAnsi code `c`, the width is
/// the AFM `WX` of the glyph WinAnsiEncoding assigns to `c`
/// ([`WINANSI_GLYPH_NAMES`]), NOT the AFM row whose StandardEncoding
/// `C` code equals `c` (0.4.6 N11: the tables previously followed
/// StandardEncoding, so Helvetica `'` read 222 (`quoteright`)
/// instead of 191 (`quotesingle`) and `` ` `` read 222
/// (`quoteleft`) instead of 333 (`grave`), and every code above
/// 126 fell back to a flat estimate although e.g. `\u{2019}` is
/// 222). AFM glyphs the URW files name differently from
/// WinAnsiEncoding (`multiply`/`divide` for `multiplication`/
/// `division`) are aliased. WinAnsi codes with no glyph (controls,
/// 0x81/0x8D/0x8F/0x90/0x9D, DEL) keep the historical family
/// estimate (556 Helvetica faces, 500 Times faces). Courier faces
/// are 600 for every glyph (see [`base14_face_width`]); the
/// Oblique faces alias their regular tables, metrically identical
/// in the AFM over the whole WinAnsi range.
///
/// A font that declares a different `/Encoding` is remapped glyph
/// by glyph in [`font_widths_for_dict`] (StandardEncoding via
/// [`STANDARD_GLYPH_NAMES`], `/Differences` by name), so these
/// tables stay the single per-face glyph-width source.
const WINANSI_GLYPH_NAMES: [Option<&'static str>; 256] = [
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    Some("space"),
    Some("exclam"),
    Some("quotedbl"),
    Some("numbersign"),
    Some("dollar"),
    Some("percent"),
    Some("ampersand"),
    Some("quotesingle"),
    Some("parenleft"),
    Some("parenright"),
    Some("asterisk"),
    Some("plus"),
    Some("comma"),
    Some("hyphen"),
    Some("period"),
    Some("slash"),
    Some("zero"),
    Some("one"),
    Some("two"),
    Some("three"),
    Some("four"),
    Some("five"),
    Some("six"),
    Some("seven"),
    Some("eight"),
    Some("nine"),
    Some("colon"),
    Some("semicolon"),
    Some("less"),
    Some("equal"),
    Some("greater"),
    Some("question"),
    Some("at"),
    Some("A"),
    Some("B"),
    Some("C"),
    Some("D"),
    Some("E"),
    Some("F"),
    Some("G"),
    Some("H"),
    Some("I"),
    Some("J"),
    Some("K"),
    Some("L"),
    Some("M"),
    Some("N"),
    Some("O"),
    Some("P"),
    Some("Q"),
    Some("R"),
    Some("S"),
    Some("T"),
    Some("U"),
    Some("V"),
    Some("W"),
    Some("X"),
    Some("Y"),
    Some("Z"),
    Some("bracketleft"),
    Some("backslash"),
    Some("bracketright"),
    Some("asciicircum"),
    Some("underscore"),
    Some("grave"),
    Some("a"),
    Some("b"),
    Some("c"),
    Some("d"),
    Some("e"),
    Some("f"),
    Some("g"),
    Some("h"),
    Some("i"),
    Some("j"),
    Some("k"),
    Some("l"),
    Some("m"),
    Some("n"),
    Some("o"),
    Some("p"),
    Some("q"),
    Some("r"),
    Some("s"),
    Some("t"),
    Some("u"),
    Some("v"),
    Some("w"),
    Some("x"),
    Some("y"),
    Some("z"),
    Some("braceleft"),
    Some("bar"),
    Some("braceright"),
    Some("asciitilde"),
    None,
    Some("Euro"),
    None,
    Some("quotesinglbase"),
    Some("florin"),
    Some("quotedblbase"),
    Some("ellipsis"),
    Some("dagger"),
    Some("daggerdbl"),
    Some("circumflex"),
    Some("perthousand"),
    Some("Scaron"),
    Some("guilsinglleft"),
    Some("OE"),
    None,
    Some("Zcaron"),
    None,
    None,
    Some("quoteleft"),
    Some("quoteright"),
    Some("quotedblleft"),
    Some("quotedblright"),
    Some("bullet"),
    Some("endash"),
    Some("emdash"),
    Some("tilde"),
    Some("trademark"),
    Some("scaron"),
    Some("guilsinglright"),
    Some("oe"),
    None,
    Some("zcaron"),
    Some("Ydieresis"),
    Some("space"),
    Some("exclamdown"),
    Some("cent"),
    Some("sterling"),
    Some("currency"),
    Some("yen"),
    Some("brokenbar"),
    Some("section"),
    Some("dieresis"),
    Some("copyright"),
    Some("ordfeminine"),
    Some("guillemotleft"),
    Some("logicalnot"),
    Some("hyphen"),
    Some("registered"),
    Some("macron"),
    Some("degree"),
    Some("plusminus"),
    Some("twosuperior"),
    Some("threesuperior"),
    Some("acute"),
    Some("mu"),
    Some("paragraph"),
    Some("periodcentered"),
    Some("cedilla"),
    Some("onesuperior"),
    Some("ordmasculine"),
    Some("guillemotright"),
    Some("onequarter"),
    Some("onehalf"),
    Some("threequarters"),
    Some("questiondown"),
    Some("Agrave"),
    Some("Aacute"),
    Some("Acircumflex"),
    Some("Atilde"),
    Some("Adieresis"),
    Some("Aring"),
    Some("AE"),
    Some("Ccedilla"),
    Some("Egrave"),
    Some("Eacute"),
    Some("Ecircumflex"),
    Some("Edieresis"),
    Some("Igrave"),
    Some("Iacute"),
    Some("Icircumflex"),
    Some("Idieresis"),
    Some("Eth"),
    Some("Ntilde"),
    Some("Ograve"),
    Some("Oacute"),
    Some("Ocircumflex"),
    Some("Otilde"),
    Some("Odieresis"),
    Some("multiplication"),
    Some("Oslash"),
    Some("Ugrave"),
    Some("Uacute"),
    Some("Ucircumflex"),
    Some("Udieresis"),
    Some("Yacute"),
    Some("Thorn"),
    Some("germandbls"),
    Some("agrave"),
    Some("aacute"),
    Some("acircumflex"),
    Some("atilde"),
    Some("adieresis"),
    Some("aring"),
    Some("ae"),
    Some("ccedilla"),
    Some("egrave"),
    Some("eacute"),
    Some("ecircumflex"),
    Some("edieresis"),
    Some("igrave"),
    Some("iacute"),
    Some("icircumflex"),
    Some("idieresis"),
    Some("eth"),
    Some("ntilde"),
    Some("ograve"),
    Some("oacute"),
    Some("ocircumflex"),
    Some("otilde"),
    Some("odieresis"),
    Some("division"),
    Some("oslash"),
    Some("ugrave"),
    Some("uacute"),
    Some("ucircumflex"),
    Some("udieresis"),
    Some("yacute"),
    Some("thorn"),
    Some("ydieresis"),
];

const STANDARD_GLYPH_NAMES: [Option<&'static str>; 256] = [
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    Some("space"),
    Some("exclam"),
    Some("quotedbl"),
    Some("numbersign"),
    Some("dollar"),
    Some("percent"),
    Some("ampersand"),
    Some("quoteright"),
    Some("parenleft"),
    Some("parenright"),
    Some("asterisk"),
    Some("plus"),
    Some("comma"),
    Some("hyphen"),
    Some("period"),
    Some("slash"),
    Some("zero"),
    Some("one"),
    Some("two"),
    Some("three"),
    Some("four"),
    Some("five"),
    Some("six"),
    Some("seven"),
    Some("eight"),
    Some("nine"),
    Some("colon"),
    Some("semicolon"),
    Some("less"),
    Some("equal"),
    Some("greater"),
    Some("question"),
    Some("at"),
    Some("A"),
    Some("B"),
    Some("C"),
    Some("D"),
    Some("E"),
    Some("F"),
    Some("G"),
    Some("H"),
    Some("I"),
    Some("J"),
    Some("K"),
    Some("L"),
    Some("M"),
    Some("N"),
    Some("O"),
    Some("P"),
    Some("Q"),
    Some("R"),
    Some("S"),
    Some("T"),
    Some("U"),
    Some("V"),
    Some("W"),
    Some("X"),
    Some("Y"),
    Some("Z"),
    Some("bracketleft"),
    Some("backslash"),
    Some("bracketright"),
    Some("asciicircum"),
    Some("underscore"),
    Some("quoteleft"),
    Some("a"),
    Some("b"),
    Some("c"),
    Some("d"),
    Some("e"),
    Some("f"),
    Some("g"),
    Some("h"),
    Some("i"),
    Some("j"),
    Some("k"),
    Some("l"),
    Some("m"),
    Some("n"),
    Some("o"),
    Some("p"),
    Some("q"),
    Some("r"),
    Some("s"),
    Some("t"),
    Some("u"),
    Some("v"),
    Some("w"),
    Some("x"),
    Some("y"),
    Some("z"),
    Some("braceleft"),
    Some("bar"),
    Some("braceright"),
    Some("asciitilde"),
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    Some("exclamdown"),
    Some("cent"),
    Some("sterling"),
    Some("fraction"),
    Some("yen"),
    Some("florin"),
    Some("section"),
    Some("currency"),
    Some("quotesingle"),
    Some("quotedblleft"),
    Some("guillemotleft"),
    Some("guilsinglleft"),
    Some("guilsinglright"),
    Some("fi"),
    Some("fl"),
    None,
    Some("endash"),
    Some("dagger"),
    Some("daggerdbl"),
    Some("periodcentered"),
    None,
    Some("paragraph"),
    Some("bullet"),
    Some("quotesinglbase"),
    Some("quotedblbase"),
    Some("quotedblright"),
    Some("guillemotright"),
    Some("ellipsis"),
    Some("perthousand"),
    None,
    Some("questiondown"),
    None,
    Some("grave"),
    Some("acute"),
    Some("circumflex"),
    Some("tilde"),
    Some("macron"),
    Some("breve"),
    Some("dotaccent"),
    Some("dieresis"),
    None,
    Some("ring"),
    Some("cedilla"),
    None,
    Some("hungarumlaut"),
    Some("ogonek"),
    Some("caron"),
    Some("emdash"),
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    Some("AE"),
    None,
    Some("ordfeminine"),
    None,
    None,
    None,
    None,
    Some("Lslash"),
    Some("Oslash"),
    Some("OE"),
    Some("ordmasculine"),
    None,
    None,
    None,
    None,
    None,
    Some("ae"),
    None,
    None,
    None,
    Some("dotlessi"),
    None,
    None,
    Some("lslash"),
    Some("oslash"),
    Some("oe"),
    Some("germandbls"),
    None,
    None,
    None,
    None,
];

/// Symbol / ZapfDingbats built-in-encoding widths and glyph
/// names, keyed by the face's own encoding code (Adobe
/// SymbolEncoding / ZapfDingbatsEncoding), transcribed from
/// the URW base-35 AFM CharMetrics on the build host
/// (`StandardSymbolsPS.afm`, `D050000L.afm`): the AFM `C`
/// code IS the built-in encoding code for these
/// font-specific encodings. Codes with no glyph carry the
/// AFM `.notdef` width.
const SYMBOL_WIDTHS: [u16; 256] = [
    250, 250, 250, 250, 250, 250, 250, 250, 250, 250, 250, 250, 250, 250, 250, 250, 250, 250, 250,
    250, 250, 250, 250, 250, 250, 250, 250, 250, 250, 250, 250, 250, 250, 333, 713, 500, 549, 833,
    778, 439, 333, 333, 500, 549, 250, 549, 250, 278, 500, 500, 500, 500, 500, 500, 500, 500, 500,
    500, 278, 278, 549, 549, 549, 444, 549, 722, 667, 722, 612, 611, 763, 603, 722, 333, 631, 722,
    686, 889, 722, 722, 768, 741, 556, 592, 611, 690, 439, 768, 645, 795, 611, 333, 863, 333, 658,
    500, 500, 631, 549, 549, 494, 439, 521, 411, 603, 329, 603, 549, 549, 576, 521, 549, 549, 521,
    549, 603, 439, 576, 713, 686, 493, 686, 494, 480, 200, 480, 549, 250, 790, 250, 250, 250, 250,
    250, 250, 250, 250, 250, 250, 250, 250, 250, 250, 250, 250, 250, 250, 250, 250, 250, 250, 250,
    250, 250, 250, 250, 250, 250, 250, 250, 750, 620, 247, 549, 167, 713, 500, 753, 753, 753, 753,
    1042, 987, 603, 987, 603, 400, 549, 411, 549, 549, 713, 494, 460, 549, 549, 549, 549, 1000,
    603, 1000, 658, 823, 686, 795, 987, 768, 768, 823, 768, 768, 713, 713, 713, 713, 713, 713, 713,
    768, 713, 790, 790, 890, 823, 549, 250, 713, 603, 603, 1042, 987, 603, 987, 603, 494, 329, 790,
    790, 786, 713, 384, 384, 384, 384, 384, 384, 494, 494, 494, 494, 250, 329, 274, 686, 686, 686,
    384, 384, 384, 384, 384, 384, 494, 494, 494, 250,
];

const ZAPF_WIDTHS: [u16; 256] = [
    278, 278, 278, 278, 278, 278, 278, 278, 278, 278, 278, 278, 278, 278, 278, 278, 278, 278, 278,
    278, 278, 278, 278, 278, 278, 278, 278, 278, 278, 278, 278, 278, 278, 974, 961, 974, 980, 719,
    789, 790, 791, 690, 960, 939, 549, 855, 911, 933, 911, 945, 974, 755, 846, 762, 761, 571, 677,
    763, 760, 759, 754, 494, 552, 537, 577, 692, 786, 788, 788, 790, 793, 794, 816, 823, 789, 841,
    823, 833, 816, 831, 923, 744, 723, 749, 790, 792, 695, 776, 768, 792, 759, 707, 708, 682, 701,
    826, 815, 789, 789, 707, 687, 696, 689, 786, 787, 713, 791, 785, 791, 873, 761, 762, 762, 759,
    759, 892, 892, 788, 784, 438, 138, 277, 415, 392, 392, 668, 668, 278, 390, 390, 317, 317, 276,
    276, 509, 509, 410, 410, 234, 234, 334, 334, 278, 278, 278, 278, 278, 278, 278, 278, 278, 278,
    278, 278, 278, 278, 278, 278, 278, 278, 278, 732, 544, 544, 910, 667, 760, 760, 776, 595, 694,
    626, 788, 788, 788, 788, 788, 788, 788, 788, 788, 788, 788, 788, 788, 788, 788, 788, 788, 788,
    788, 788, 788, 788, 788, 788, 788, 788, 788, 788, 788, 788, 788, 788, 788, 788, 788, 788, 788,
    788, 788, 788, 894, 838, 1016, 458, 748, 924, 748, 918, 927, 928, 928, 834, 873, 828, 924, 924,
    917, 930, 931, 463, 883, 836, 836, 867, 867, 696, 696, 874, 278, 874, 760, 946, 771, 865, 771,
    888, 967, 888, 831, 873, 927, 970, 918, 278,
];

const SYMBOL_GLYPH_NAMES: [Option<&'static str>; 256] = [
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    Some("space"),
    Some("exclam"),
    Some("universal"),
    Some("numbersign"),
    Some("existential"),
    Some("percent"),
    Some("ampersand"),
    Some("suchthat"),
    Some("parenleft"),
    Some("parenright"),
    Some("asteriskmath"),
    Some("plus"),
    Some("comma"),
    Some("minus"),
    Some("period"),
    Some("slash"),
    Some("zero"),
    Some("one"),
    Some("two"),
    Some("three"),
    Some("four"),
    Some("five"),
    Some("six"),
    Some("seven"),
    Some("eight"),
    Some("nine"),
    Some("colon"),
    Some("semicolon"),
    Some("less"),
    Some("equal"),
    Some("greater"),
    Some("question"),
    Some("congruent"),
    Some("Alpha"),
    Some("Beta"),
    Some("Chi"),
    Some("Delta"),
    Some("Epsilon"),
    Some("Phi"),
    Some("Gamma"),
    Some("Eta"),
    Some("Iota"),
    Some("theta1"),
    Some("Kappa"),
    Some("Lambda"),
    Some("Mu"),
    Some("Nu"),
    Some("Omicron"),
    Some("Pi"),
    Some("Theta"),
    Some("Rho"),
    Some("Sigma"),
    Some("Tau"),
    Some("Upsilon"),
    Some("sigma1"),
    Some("Omega"),
    Some("Xi"),
    Some("Psi"),
    Some("Zeta"),
    Some("bracketleft"),
    Some("therefore"),
    Some("bracketright"),
    Some("perpendicular"),
    Some("underscore"),
    Some("radicalex"),
    Some("alpha"),
    Some("beta"),
    Some("chi"),
    Some("delta"),
    Some("epsilon"),
    Some("phi"),
    Some("gamma"),
    Some("eta"),
    Some("iota"),
    Some("phi1"),
    Some("kappa"),
    Some("lambda"),
    Some("mu"),
    Some("nu"),
    Some("omicron"),
    Some("pi"),
    Some("theta"),
    Some("rho"),
    Some("sigma"),
    Some("tau"),
    Some("upsilon"),
    Some("omega1"),
    Some("omega"),
    Some("xi"),
    Some("psi"),
    Some("zeta"),
    Some("braceleft"),
    Some("bar"),
    Some("braceright"),
    Some("similar"),
    None,
    Some("apple"),
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    Some("Euro"),
    Some("Upsilon1"),
    Some("minute"),
    Some("lessequal"),
    Some("fraction"),
    Some("infinity"),
    Some("florin"),
    Some("club"),
    Some("diamond"),
    Some("heart"),
    Some("spade"),
    Some("arrowboth"),
    Some("arrowleft"),
    Some("arrowup"),
    Some("arrowright"),
    Some("arrowdown"),
    Some("degree"),
    Some("plusminus"),
    Some("second"),
    Some("greaterequal"),
    Some("multiply"),
    Some("proportional"),
    Some("partialdiff"),
    Some("bullet"),
    Some("divide"),
    Some("notequal"),
    Some("equivalence"),
    Some("approxequal"),
    Some("ellipsis"),
    Some("arrowvertex"),
    Some("arrowhorizex"),
    Some("carriagereturn"),
    Some("aleph"),
    Some("Ifraktur"),
    Some("Rfraktur"),
    Some("weierstrass"),
    Some("circlemultiply"),
    Some("circleplus"),
    Some("emptyset"),
    Some("intersection"),
    Some("union"),
    Some("propersuperset"),
    Some("reflexsuperset"),
    Some("notsubset"),
    Some("propersubset"),
    Some("reflexsubset"),
    Some("element"),
    Some("notelement"),
    Some("angle"),
    Some("gradient"),
    Some("registerserif"),
    Some("copyrightserif"),
    Some("trademarkserif"),
    Some("product"),
    Some("radical"),
    Some("dotmath"),
    Some("logicalnot"),
    Some("logicaland"),
    Some("logicalor"),
    Some("arrowdblboth"),
    Some("arrowdblleft"),
    Some("arrowdblup"),
    Some("arrowdblright"),
    Some("arrowdbldown"),
    Some("lozenge"),
    Some("angleleft"),
    Some("registersans"),
    Some("copyrightsans"),
    Some("trademarksans"),
    Some("summation"),
    Some("parenlefttp"),
    Some("parenleftex"),
    Some("parenleftbt"),
    Some("bracketlefttp"),
    Some("bracketleftex"),
    Some("bracketleftbt"),
    Some("bracelefttp"),
    Some("braceleftmid"),
    Some("braceleftbt"),
    Some("braceex"),
    None,
    Some("angleright"),
    Some("integral"),
    Some("integraltp"),
    Some("integralex"),
    Some("integralbt"),
    Some("parenrighttp"),
    Some("parenrightex"),
    Some("parenrightbt"),
    Some("bracketrighttp"),
    Some("bracketrightex"),
    Some("bracketrightbt"),
    Some("bracerighttp"),
    Some("bracerightmid"),
    Some("bracerightbt"),
    None,
];

const ZAPF_GLYPH_NAMES: [Option<&'static str>; 256] = [
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    Some("space"),
    Some("a1"),
    Some("a2"),
    Some("a202"),
    Some("a3"),
    Some("a4"),
    Some("a5"),
    Some("a119"),
    Some("a118"),
    Some("a117"),
    Some("a11"),
    Some("a12"),
    Some("a13"),
    Some("a14"),
    Some("a15"),
    Some("a16"),
    Some("a105"),
    Some("a17"),
    Some("a18"),
    Some("a19"),
    Some("a20"),
    Some("a21"),
    Some("a22"),
    Some("a23"),
    Some("a24"),
    Some("a25"),
    Some("a26"),
    Some("a27"),
    Some("a28"),
    Some("a6"),
    Some("a7"),
    Some("a8"),
    Some("a9"),
    Some("a10"),
    Some("a29"),
    Some("a30"),
    Some("a31"),
    Some("a32"),
    Some("a33"),
    Some("a34"),
    Some("a35"),
    Some("a36"),
    Some("a37"),
    Some("a38"),
    Some("a39"),
    Some("a40"),
    Some("a41"),
    Some("a42"),
    Some("a43"),
    Some("a44"),
    Some("a45"),
    Some("a46"),
    Some("a47"),
    Some("a48"),
    Some("a49"),
    Some("a50"),
    Some("a51"),
    Some("a52"),
    Some("a53"),
    Some("a54"),
    Some("a55"),
    Some("a56"),
    Some("a57"),
    Some("a58"),
    Some("a59"),
    Some("a60"),
    Some("a61"),
    Some("a62"),
    Some("a63"),
    Some("a64"),
    Some("a65"),
    Some("a66"),
    Some("a67"),
    Some("a68"),
    Some("a69"),
    Some("a70"),
    Some("a71"),
    Some("a72"),
    Some("a73"),
    Some("a74"),
    Some("a203"),
    Some("a75"),
    Some("a204"),
    Some("a76"),
    Some("a77"),
    Some("a78"),
    Some("a79"),
    Some("a81"),
    Some("a82"),
    Some("a83"),
    Some("a84"),
    Some("a97"),
    Some("a98"),
    Some("a99"),
    Some("a100"),
    None,
    Some("a89"),
    Some("a90"),
    Some("a93"),
    Some("a94"),
    Some("a91"),
    Some("a92"),
    Some("a205"),
    Some("a85"),
    Some("a206"),
    Some("a86"),
    Some("a87"),
    Some("a88"),
    Some("a95"),
    Some("a96"),
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    Some("a101"),
    Some("a102"),
    Some("a103"),
    Some("a104"),
    Some("a106"),
    Some("a107"),
    Some("a108"),
    Some("a112"),
    Some("a111"),
    Some("a110"),
    Some("a109"),
    Some("a120"),
    Some("a121"),
    Some("a122"),
    Some("a123"),
    Some("a124"),
    Some("a125"),
    Some("a126"),
    Some("a127"),
    Some("a128"),
    Some("a129"),
    Some("a130"),
    Some("a131"),
    Some("a132"),
    Some("a133"),
    Some("a134"),
    Some("a135"),
    Some("a136"),
    Some("a137"),
    Some("a138"),
    Some("a139"),
    Some("a140"),
    Some("a141"),
    Some("a142"),
    Some("a143"),
    Some("a144"),
    Some("a145"),
    Some("a146"),
    Some("a147"),
    Some("a148"),
    Some("a149"),
    Some("a150"),
    Some("a151"),
    Some("a152"),
    Some("a153"),
    Some("a154"),
    Some("a155"),
    Some("a156"),
    Some("a157"),
    Some("a158"),
    Some("a159"),
    Some("a160"),
    Some("a161"),
    Some("a163"),
    Some("a164"),
    Some("a196"),
    Some("a165"),
    Some("a192"),
    Some("a166"),
    Some("a167"),
    Some("a168"),
    Some("a169"),
    Some("a170"),
    Some("a171"),
    Some("a172"),
    Some("a173"),
    Some("a162"),
    Some("a174"),
    Some("a175"),
    Some("a176"),
    Some("a177"),
    Some("a178"),
    Some("a179"),
    Some("a193"),
    Some("a180"),
    Some("a199"),
    Some("a181"),
    Some("a200"),
    Some("a182"),
    None,
    Some("a201"),
    Some("a183"),
    Some("a184"),
    Some("a197"),
    Some("a185"),
    Some("a194"),
    Some("a198"),
    Some("a186"),
    Some("a195"),
    Some("a187"),
    Some("a188"),
    Some("a189"),
    Some("a190"),
    Some("a191"),
    None,
];

const HELVETICA_WINANSI: [u16; 256] = [
    556, 556, 556, 556, 556, 556, 556, 556, 556, 556, 556, 556, 556, 556, 556, 556, 556, 556, 556,
    556, 556, 556, 556, 556, 556, 556, 556, 556, 556, 556, 556, 556, 278, 278, 355, 556, 556, 889,
    667, 191, 333, 333, 389, 584, 278, 333, 278, 278, 556, 556, 556, 556, 556, 556, 556, 556, 556,
    556, 278, 278, 584, 584, 584, 556, 1015, 667, 667, 722, 722, 667, 611, 778, 722, 278, 500, 667,
    556, 833, 722, 778, 667, 778, 722, 667, 611, 722, 667, 944, 667, 667, 611, 278, 278, 278, 469,
    556, 333, 556, 556, 500, 556, 556, 278, 556, 556, 222, 222, 500, 222, 833, 556, 556, 556, 556,
    333, 500, 278, 556, 500, 722, 500, 500, 500, 334, 260, 334, 584, 556, 556, 556, 222, 556, 333,
    1000, 556, 556, 333, 1000, 667, 333, 1000, 556, 611, 556, 556, 222, 222, 333, 333, 350, 556,
    1000, 333, 1000, 500, 333, 944, 556, 500, 667, 278, 333, 556, 556, 556, 556, 260, 556, 333,
    737, 370, 556, 584, 333, 737, 333, 400, 584, 333, 333, 333, 556, 537, 278, 333, 333, 365, 556,
    834, 834, 834, 611, 667, 667, 667, 667, 667, 667, 1000, 722, 667, 667, 667, 667, 278, 278, 278,
    278, 722, 722, 778, 778, 778, 778, 778, 584, 778, 722, 722, 722, 722, 667, 667, 611, 556, 556,
    556, 556, 556, 556, 889, 500, 556, 556, 556, 556, 278, 278, 278, 278, 556, 556, 556, 556, 556,
    556, 556, 584, 611, 556, 556, 556, 556, 500, 556, 500,
];

const HELVETICA_BOLD_WINANSI: [u16; 256] = [
    556, 556, 556, 556, 556, 556, 556, 556, 556, 556, 556, 556, 556, 556, 556, 556, 556, 556, 556,
    556, 556, 556, 556, 556, 556, 556, 556, 556, 556, 556, 556, 556, 278, 333, 474, 556, 556, 889,
    722, 238, 333, 333, 389, 584, 278, 333, 278, 278, 556, 556, 556, 556, 556, 556, 556, 556, 556,
    556, 333, 333, 584, 584, 584, 611, 975, 722, 722, 722, 722, 667, 611, 778, 722, 278, 556, 722,
    611, 833, 722, 778, 667, 778, 722, 667, 611, 722, 667, 944, 667, 667, 611, 333, 278, 333, 584,
    556, 333, 556, 611, 556, 611, 556, 333, 611, 611, 278, 278, 556, 278, 889, 611, 611, 611, 611,
    389, 556, 333, 611, 556, 778, 556, 556, 500, 389, 280, 389, 584, 556, 556, 556, 278, 556, 500,
    1000, 556, 556, 333, 1000, 667, 333, 1000, 556, 611, 556, 556, 278, 278, 500, 500, 350, 556,
    1000, 333, 1000, 556, 333, 944, 556, 500, 667, 278, 333, 556, 556, 556, 556, 280, 556, 333,
    737, 370, 556, 584, 333, 737, 333, 400, 584, 333, 333, 333, 611, 556, 278, 333, 333, 365, 556,
    834, 834, 834, 611, 722, 722, 722, 722, 722, 722, 1000, 722, 667, 667, 667, 667, 278, 278, 278,
    278, 722, 722, 778, 778, 778, 778, 778, 584, 778, 722, 722, 722, 722, 667, 667, 611, 556, 556,
    556, 556, 556, 556, 889, 556, 556, 556, 556, 556, 278, 278, 278, 278, 611, 611, 611, 611, 611,
    611, 611, 584, 611, 611, 611, 611, 611, 556, 611, 556,
];

const TIMES_WINANSI: [u16; 256] = [
    500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500,
    500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 250, 333, 408, 500, 500, 833,
    778, 180, 333, 333, 500, 564, 250, 333, 250, 278, 500, 500, 500, 500, 500, 500, 500, 500, 500,
    500, 278, 278, 564, 564, 564, 444, 921, 722, 667, 667, 722, 611, 556, 722, 722, 333, 389, 722,
    611, 889, 722, 722, 556, 722, 667, 556, 611, 722, 722, 944, 722, 722, 611, 333, 278, 333, 469,
    500, 333, 444, 500, 444, 500, 444, 333, 500, 500, 278, 278, 500, 278, 778, 500, 500, 500, 500,
    333, 389, 278, 500, 500, 722, 500, 500, 444, 480, 200, 480, 541, 500, 500, 500, 333, 500, 444,
    1000, 500, 500, 333, 1000, 556, 333, 889, 500, 611, 500, 500, 333, 333, 444, 444, 350, 500,
    1000, 333, 980, 389, 333, 722, 500, 444, 722, 250, 333, 500, 500, 500, 500, 200, 500, 333, 760,
    276, 500, 564, 333, 760, 333, 400, 564, 300, 300, 333, 500, 453, 250, 333, 300, 310, 500, 750,
    750, 750, 444, 722, 722, 722, 722, 722, 722, 889, 667, 611, 611, 611, 611, 333, 333, 333, 333,
    722, 722, 722, 722, 722, 722, 722, 564, 722, 722, 722, 722, 722, 722, 556, 500, 444, 444, 444,
    444, 444, 444, 667, 444, 444, 444, 444, 444, 278, 278, 278, 278, 500, 500, 500, 500, 500, 500,
    500, 564, 500, 500, 500, 500, 500, 500, 500, 500,
];

const TIMES_BOLD_WINANSI: [u16; 256] = [
    500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500,
    500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 250, 333, 555, 500, 500, 1000,
    833, 278, 333, 333, 500, 570, 250, 333, 250, 278, 500, 500, 500, 500, 500, 500, 500, 500, 500,
    500, 333, 333, 570, 570, 570, 500, 930, 722, 667, 722, 722, 667, 611, 778, 778, 389, 500, 778,
    667, 944, 722, 778, 611, 778, 722, 556, 667, 722, 722, 1000, 722, 722, 667, 333, 278, 333, 581,
    500, 333, 500, 556, 444, 556, 444, 333, 500, 556, 278, 333, 556, 278, 833, 556, 500, 556, 556,
    444, 389, 333, 556, 500, 722, 500, 500, 444, 394, 220, 394, 520, 500, 500, 500, 333, 500, 500,
    1000, 500, 500, 333, 1000, 556, 333, 1000, 500, 667, 500, 500, 333, 333, 500, 500, 350, 500,
    1000, 333, 1000, 389, 333, 722, 500, 444, 722, 250, 333, 500, 500, 500, 500, 220, 500, 333,
    747, 300, 500, 570, 333, 747, 333, 400, 570, 300, 300, 333, 556, 540, 250, 333, 300, 330, 500,
    750, 750, 750, 500, 722, 722, 722, 722, 722, 722, 1000, 722, 667, 667, 667, 667, 389, 389, 389,
    389, 722, 722, 778, 778, 778, 778, 778, 570, 778, 722, 722, 722, 722, 722, 611, 556, 500, 500,
    500, 500, 500, 500, 722, 444, 444, 444, 444, 444, 278, 278, 278, 278, 500, 556, 500, 500, 500,
    500, 500, 570, 500, 556, 556, 556, 556, 500, 556, 500,
];

const TIMES_ITALIC_WINANSI: [u16; 256] = [
    500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500,
    500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 250, 333, 420, 500, 500, 833,
    778, 214, 333, 333, 500, 675, 250, 333, 250, 278, 500, 500, 500, 500, 500, 500, 500, 500, 500,
    500, 333, 333, 675, 675, 675, 500, 920, 611, 611, 667, 722, 611, 611, 722, 722, 333, 444, 667,
    556, 833, 667, 722, 611, 722, 611, 500, 556, 722, 611, 833, 611, 556, 556, 389, 278, 389, 422,
    500, 333, 500, 500, 444, 500, 444, 278, 500, 500, 278, 278, 444, 278, 722, 500, 500, 500, 500,
    389, 389, 278, 500, 444, 667, 444, 444, 389, 400, 275, 400, 541, 500, 500, 500, 333, 500, 556,
    889, 500, 500, 333, 1000, 500, 333, 944, 500, 556, 500, 500, 333, 333, 556, 556, 350, 500, 889,
    333, 980, 389, 333, 667, 500, 389, 556, 250, 389, 500, 500, 500, 500, 275, 500, 333, 760, 276,
    500, 675, 333, 760, 333, 400, 675, 300, 300, 333, 500, 523, 250, 333, 300, 310, 500, 750, 750,
    750, 500, 611, 611, 611, 611, 611, 611, 889, 667, 611, 611, 611, 611, 333, 333, 333, 333, 722,
    667, 722, 722, 722, 722, 722, 675, 722, 722, 722, 722, 722, 556, 611, 500, 500, 500, 500, 500,
    500, 500, 667, 444, 444, 444, 444, 444, 278, 278, 278, 278, 500, 500, 500, 500, 500, 500, 500,
    675, 500, 500, 500, 500, 500, 444, 500, 444,
];

const TIMES_BOLD_ITALIC_WINANSI: [u16; 256] = [
    500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500,
    500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 500, 250, 389, 555, 500, 500, 833,
    778, 278, 333, 333, 500, 570, 250, 333, 250, 278, 500, 500, 500, 500, 500, 500, 500, 500, 500,
    500, 333, 333, 570, 570, 570, 500, 832, 667, 667, 667, 722, 667, 667, 722, 778, 389, 500, 667,
    611, 889, 722, 722, 611, 722, 667, 556, 611, 722, 667, 889, 667, 611, 611, 333, 278, 333, 570,
    500, 333, 500, 500, 444, 500, 444, 333, 500, 556, 278, 278, 500, 278, 778, 556, 500, 500, 500,
    389, 389, 278, 556, 444, 667, 500, 444, 389, 348, 220, 348, 570, 500, 500, 500, 333, 500, 500,
    1000, 500, 500, 333, 1000, 556, 333, 944, 500, 611, 500, 500, 333, 333, 500, 500, 350, 500,
    1000, 333, 1000, 389, 333, 722, 500, 389, 611, 250, 389, 500, 500, 500, 500, 220, 500, 333,
    747, 266, 500, 606, 333, 747, 333, 400, 570, 300, 300, 333, 576, 500, 250, 333, 300, 300, 500,
    750, 750, 750, 500, 667, 667, 667, 667, 667, 667, 944, 667, 667, 667, 667, 667, 389, 389, 389,
    389, 722, 722, 722, 722, 722, 722, 722, 570, 722, 722, 722, 722, 722, 611, 611, 500, 500, 500,
    500, 500, 500, 500, 722, 444, 444, 444, 444, 444, 278, 278, 278, 278, 500, 556, 500, 500, 500,
    500, 500, 570, 500, 556, 556, 556, 556, 444, 500, 444,
];

/// Base-14 face a font belongs to, by `/BaseFont` name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Base14Face {
    Helvetica,
    HelveticaBold,
    HelveticaOblique,
    HelveticaBoldOblique,
    TimesRoman,
    TimesBold,
    TimesItalic,
    TimesBoldItalic,
    Courier,
    Symbol,
    ZapfDingbats,
}

/// The built-in Symbol/ZapfDingbats face named by `base_font`,
/// if it names one of those exact fonts: the normalised key
/// (subset prefix stripped, separators removed — see
/// [`base_font_key`]) is the base name alone or followed only
/// by a style word, so `Symbol`, `ABCDEF+Symbol`,
/// `Symbol,Bold` and the Monotype `SymbolMT` (with the same
/// style suffixes) qualify but `SegoeUISymbol`, `Symbola` and
/// `FooZapfDingbats` do not. Shared by the face and
/// built-in-encoding lookups so the two can never disagree.
fn builtin_symbol_face(base_font: &str) -> Option<Base14Face> {
    let key = base_font_key(base_font);
    for (name, face) in [
        ("symbol", Base14Face::Symbol),
        // /SymbolMT is the Monotype Symbol face: same Symbol
        // metrics/encoding as /Symbol, with the `mt` (plus any
        // style suffix after it) part of the base name, not a
        // style word of its own.
        ("symbolmt", Base14Face::Symbol),
        ("zapfdingbats", Base14Face::ZapfDingbats),
    ] {
        let Some(rest) = key.strip_prefix(name) else {
            continue;
        };
        if matches!(
            rest,
            "" | "bold"
                | "italic"
                | "oblique"
                | "regular"
                | "roman"
                | "bolditalic"
                | "boldoblique"
                | "italicbold"
                | "obliquebold"
        ) {
            return Some(face);
        }
    }
    None
}

fn base14_face_of(base_font: &str) -> Base14Face {
    if let Some(face) = builtin_symbol_face(base_font) {
        return face;
    }
    let lower = base_font.to_lowercase();
    let bold = lower.contains("bold");
    let slanted = lower.contains("italic") || lower.contains("oblique");
    if lower.contains("courier") || lower.contains("mono") {
        Base14Face::Courier
    } else if lower.contains("times") {
        match (bold, slanted) {
            (true, true) => Base14Face::TimesBoldItalic,
            (true, false) => Base14Face::TimesBold,
            (false, true) => Base14Face::TimesItalic,
            (false, false) => Base14Face::TimesRoman,
        }
    } else {
        match (bold, slanted) {
            (true, true) => Base14Face::HelveticaBoldOblique,
            (true, false) => Base14Face::HelveticaBold,
            (false, true) => Base14Face::HelveticaOblique,
            (false, false) => Base14Face::Helvetica,
        }
    }
}

/// WinAnsi width table for a face (`None` for Courier, whose
/// every glyph is 600 wide in the AFM).
fn base14_winansi_table(face: Base14Face) -> Option<&'static [u16; 256]> {
    Some(match face {
        Base14Face::Helvetica | Base14Face::HelveticaOblique => &HELVETICA_WINANSI,
        Base14Face::HelveticaBold | Base14Face::HelveticaBoldOblique => &HELVETICA_BOLD_WINANSI,
        Base14Face::TimesRoman => &TIMES_WINANSI,
        Base14Face::TimesBold => &TIMES_BOLD_WINANSI,
        Base14Face::TimesItalic => &TIMES_ITALIC_WINANSI,
        Base14Face::TimesBoldItalic => &TIMES_BOLD_ITALIC_WINANSI,
        Base14Face::Courier => return None,
        // Symbol / ZapfDingbats are keyed by their own built-in
        // encodings, not WinAnsi; their tables stand in here so
        // `face_widths` yields each face's fallback advances.
        Base14Face::Symbol => &SYMBOL_WIDTHS,
        Base14Face::ZapfDingbats => &ZAPF_WIDTHS,
    })
}

/// Advance width of one WinAnsi byte for a base-14 face, in
/// thousandths of an em, from the face's AFM table (Courier: 600
/// for every glyph).
fn base14_face_width(face: Base14Face, byte: u8) -> f64 {
    if let Some(table) = base14_winansi_table(face) {
        return f64::from(table[usize::from(byte)]);
    }
    600.0
}

/// Width of a named glyph for a face, via the glyph's WinAnsi
/// code when it has one, else via the small set of AFM glyphs
/// WinAnsiEncoding does not carry (the StandardEncoding-only
/// ligatures/accents below). `None` for names no table knows, so
/// callers keep their previous estimate for that code.
fn glyph_width(face: Base14Face, name: &str) -> Option<f64> {
    // Symbol / ZapfDingbats glyph names live in their own
    // font-specific encodings, never WinAnsi: resolve the name in
    // the face's own vector first.
    let symbol_like: Option<(&[Option<&str>; 256], &[u16; 256])> = match face {
        Base14Face::Symbol => Some((&SYMBOL_GLYPH_NAMES, &SYMBOL_WIDTHS)),
        Base14Face::ZapfDingbats => Some((&ZAPF_GLYPH_NAMES, &ZAPF_WIDTHS)),
        _ => None,
    };
    if let Some((names, table)) = symbol_like {
        return names
            .iter()
            .position(|g| *g == Some(name))
            .map(|code| f64::from(table[code]));
    }
    if let Some(code) = WINANSI_GLYPH_NAMES.iter().position(|g| *g == Some(name)) {
        return Some(base14_face_width(face, code as u8));
    }
    if face == Base14Face::Courier {
        return match name {
            "Lslash" | "breve" | "caron" | "divide" | "dotaccent" | "dotlessi" | "fi" | "fl"
            | "fraction" | "hungarumlaut" | "lslash" | "multiply" | "ogonek" | "ring" => {
                Some(600.0)
            }
            _ => None,
        };
    }
    let width: u16 = match (face, name) {
        (_, "breve" | "caron" | "dotaccent" | "hungarumlaut" | "ogonek" | "ring") => 333,
        (_, "dotlessi") => 278,
        // `fraction` (StandardEncoding 0xA4): the Adobe
        // base-14 AFM — the defining metrics for the base-14
        // faces, as tabulated in pdf-extract's
        // AdobeStandardEncoding tables — gives WX 167 in every
        // Helvetica face and every Times face. (The URW
        // NimbusSans clone metrics differ here and must not be
        // used for the Adobe-named base-14 faces; Courier is
        // handled above at 600.)
        (
            Base14Face::Helvetica
            | Base14Face::HelveticaOblique
            | Base14Face::HelveticaBold
            | Base14Face::HelveticaBoldOblique
            | Base14Face::TimesRoman
            | Base14Face::TimesBold
            | Base14Face::TimesItalic
            | Base14Face::TimesBoldItalic,
            "fraction",
        ) => 167,
        (Base14Face::Helvetica | Base14Face::HelveticaOblique, "fi" | "fl") => 500,
        (Base14Face::HelveticaBold | Base14Face::HelveticaBoldOblique, "fi" | "fl") => 611,
        (Base14Face::Helvetica | Base14Face::HelveticaOblique, "Lslash") => 556,
        (Base14Face::HelveticaBold | Base14Face::HelveticaBoldOblique, "Lslash") => 611,
        (Base14Face::Helvetica | Base14Face::HelveticaOblique, "lslash") => 222,
        (Base14Face::HelveticaBold | Base14Face::HelveticaBoldOblique, "lslash") => 278,
        (Base14Face::TimesRoman, "fi" | "fl") => 556,
        (Base14Face::TimesBold, "fi" | "fl") => 556,
        (Base14Face::TimesItalic, "fi" | "fl") => 500,
        (Base14Face::TimesBoldItalic, "fi" | "fl") => 556,
        (Base14Face::TimesRoman, "Lslash") => 611,
        (Base14Face::TimesBold, "Lslash") => 667,
        (Base14Face::TimesItalic, "Lslash") => 556,
        (Base14Face::TimesBoldItalic, "Lslash") => 611,
        (Base14Face::TimesRoman, "lslash") => 278,
        (Base14Face::TimesBold, "lslash") => 278,
        (Base14Face::TimesItalic, "lslash") => 278,
        (Base14Face::TimesBoldItalic, "lslash") => 278,
        // `multiply`/`divide` have no code in the WinAnsi or
        // Standard tables above; AFM by-name widths per face
        // (NimbusSans-* 584, NimbusRoman 564/570/675/570).
        (Base14Face::Helvetica | Base14Face::HelveticaOblique, "multiply" | "divide") => 584,
        (Base14Face::HelveticaBold | Base14Face::HelveticaBoldOblique, "multiply" | "divide") => {
            584
        }
        (Base14Face::TimesRoman, "multiply" | "divide") => 564,
        (Base14Face::TimesBold | Base14Face::TimesBoldItalic, "multiply" | "divide") => 570,
        (Base14Face::TimesItalic, "multiply" | "divide") => 675,
        _ => return None,
    };
    Some(f64::from(width))
}

/// A font's built-in encoding: what its codes mean when it
/// declares no `/Encoding` (PDF 32000 §5.5.5 — the standard
/// fourteen fonts carry built-in encodings). The text faces use
/// StandardEncoding; Symbol and ZapfDingbats are font-specific;
/// any other font keeps the WinAnsi-keyed family table, as
/// before (its built-in encoding is its embedded font's, which
/// this crate cannot know without `/Widths`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BuiltinEncoding {
    Standard,
    Symbol,
    ZapfDingbats,
    WinAnsi,
}

/// Normalised `/BaseFont` key for built-in-encoding lookup:
/// subset prefix (`ABCDEF+`) stripped, lowercased, with
/// `-`, `_` and spaces removed (`Helvetica-BoldOblique` and
/// `HelveticaBoldOblique` key identically).
fn base_font_key(base_font: &str) -> String {
    let bytes = base_font.as_bytes();
    let name =
        if bytes.len() > 7 && bytes[6] == b'+' && bytes[..6].iter().all(|b| b.is_ascii_uppercase())
        {
            &base_font[7..]
        } else {
            base_font
        };
    name.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn builtin_encoding_of(base_font: &str) -> BuiltinEncoding {
    match builtin_symbol_face(base_font) {
        Some(Base14Face::Symbol) => return BuiltinEncoding::Symbol,
        Some(Base14Face::ZapfDingbats) => return BuiltinEncoding::ZapfDingbats,
        _ => {}
    }
    let key = base_font_key(base_font);
    if matches!(
        key.as_str(),
        "helvetica"
            | "helveticabold"
            | "helveticaoblique"
            | "helveticaboldoblique"
            | "timesroman"
            | "timesbold"
            | "timesitalic"
            | "timesbolditalic"
            | "courier"
            | "courierbold"
            | "courieroblique"
            | "courierboldoblique"
    ) {
        BuiltinEncoding::Standard
    } else {
        BuiltinEncoding::WinAnsi
    }
}

/// Remap `widths` in place so each code carries the Standard-
/// encoding glyph's width for `face` (codes with no Standard
/// glyph keep their incoming width).
fn apply_standard_encoding(face: Base14Face, widths: &mut FontWidths) {
    for (code, glyph) in STANDARD_GLYPH_NAMES.iter().enumerate() {
        if let Some(name) = glyph {
            if let Some(w) = glyph_width(face, name) {
                widths[code] = w;
            }
        }
    }
}

/// Widths for a face with NO declared `/Encoding`: its built-in
/// encoding applied over the family table (Symbol/ZapfDingbats
/// tables are already keyed by their own encodings).
fn builtin_widths(face: Base14Face, builtin: BuiltinEncoding) -> FontWidths {
    let mut widths = face_widths(face);
    if builtin == BuiltinEncoding::Standard {
        apply_standard_encoding(face, &mut widths);
    }
    widths
}

/// Reset `widths` to the face's WinAnsi-keyed table (for the
/// Symbol/ZapfDingbats faces that IS their own-encoding table —
/// a declared WinAnsiEncoding on those faces is not a shape
/// this crate remaps).
fn reset_winansi_widths(face: Base14Face, widths: &mut FontWidths) {
    *widths = face_widths(face);
}

/// Remap `widths` (starting from the font's built-in-encoding
/// widths — see [`builtin_widths`]) through a font's declared
/// `/Encoding`: StandardEncoding selects the Standard glyph at
/// each code, an encoding dictionary applies its `/BaseEncoding`
/// (absent = the built-in encoding, already in place) and then
/// `/Differences` by glyph name. WinAnsiEncoding and
/// PDFDocEncoding reset to the WinAnsi-keyed tables; MacRoman is
/// not remapped by name beyond that reset (its high half
/// differs — a MacRoman font without `/Widths` keeps the
/// WinAnsi estimates, as before this fix).
fn apply_font_encoding(
    doc: &lopdf::Document,
    dict: &Dictionary,
    effective: &Dictionary,
    face: Base14Face,
    widths: &mut FontWidths,
) {
    let encoding = dict
        .get(b"Encoding")
        .ok()
        .or_else(|| effective.get(b"Encoding").ok());
    let Some(encoding) = encoding.map(|o| resolve_ref(doc, o)).cloned() else {
        return;
    };
    match &encoding {
        Object::Name(name) => match name.as_slice() {
            b"StandardEncoding" => {
                reset_winansi_widths(face, widths);
                apply_standard_encoding(face, widths);
            }
            b"WinAnsiEncoding" | b"PDFDocEncoding" | b"MacRomanEncoding" => {
                reset_winansi_widths(face, widths);
            }
            _ => {}
        },
        Object::Dictionary(enc) => {
            let base_name: Option<Vec<u8>> =
                match enc.get(b"BaseEncoding").ok().map(|o| resolve_ref(doc, o)) {
                    Some(Object::Name(name)) => Some(name.clone()),
                    _ => None,
                };
            match base_name.as_deref() {
                Some(b"StandardEncoding") => {
                    reset_winansi_widths(face, widths);
                    apply_standard_encoding(face, widths);
                }
                Some(b"WinAnsiEncoding") | Some(b"PDFDocEncoding") | Some(b"MacRomanEncoding") => {
                    reset_winansi_widths(face, widths);
                }
                _ => {}
            }
            let Some(Object::Array(diffs)) =
                enc.get(b"Differences").ok().map(|o| resolve_ref(doc, o))
            else {
                return;
            };
            let mut code: usize = 0;
            for item in diffs {
                match resolve_ref(doc, item) {
                    Object::Integer(v) => {
                        code = usize::try_from(*v).unwrap_or(usize::MAX);
                    }
                    Object::Real(v) => {
                        code = if *v >= 0.0 && v.fract() == 0.0 {
                            *v as usize
                        } else {
                            usize::MAX
                        };
                    }
                    Object::Name(name) if code < widths.len() => {
                        if let Ok(glyph) = std::str::from_utf8(name) {
                            if let Some(w) = glyph_width(face, glyph) {
                                widths[code] = w;
                            }
                        }
                        code += 1;
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

/// Helvetica (regular face) WinAnsi advance width of one byte —
/// the face/encoding drawn replacement text is set in (see the
/// font dictionary built in `replace_text_with_options`), so
/// fitting and TJ-preservation math for the replacement itself
/// always uses this table.
fn helvetica_width(byte: u8) -> u32 {
    u32::from(HELVETICA_WINANSI[usize::from(byte)])
}

fn helvetica_widths() -> FontWidths {
    std::array::from_fn(|i| f64::from(helvetica_width(i as u8)))
}

fn face_widths(face: Base14Face) -> FontWidths {
    std::array::from_fn(|i| base14_face_width(face, i as u8))
}

/// Resolve an indirect reference (one hop at a time is enough here;
/// unresolved references yield themselves).
fn resolve_ref<'a>(doc: &'a lopdf::Document, obj: &'a Object) -> &'a Object {
    match obj {
        Object::Reference(id) => doc.get_object(*id).unwrap_or(obj),
        _ => obj,
    }
}

/// The dictionary carrying a font's `/BaseFont` and `/Widths`:
/// Type0 fonts take both from their first descendant.
fn effective_font_dict<'a>(doc: &'a lopdf::Document, dict: &'a Dictionary) -> &'a Dictionary {
    let subtype = dict
        .get(b"Subtype")
        .ok()
        .map(|o| resolve_ref(doc, o))
        .and_then(|o| {
            if let Object::Name(name) = o {
                Some(String::from_utf8_lossy(name).into_owned())
            } else {
                None
            }
        })
        .unwrap_or_default();
    if subtype != "Type0" {
        return dict;
    }
    dict.get(b"DescendantFonts")
        .ok()
        .map(|o| resolve_ref(doc, o))
        .and_then(|o| {
            if let Object::Array(items) = o {
                items.first().map(|item| resolve_ref(doc, item))
            } else {
                None
            }
        })
        .and_then(|o| {
            if let Object::Dictionary(inner) = o {
                Some(inner)
            } else {
                None
            }
        })
        .unwrap_or(dict)
}

/// `/BaseFont` name of a font dictionary with any subset prefix
/// (`ABCDEF+`) stripped — the form core span `font_name` carries.
fn base_font_name(doc: &lopdf::Document, dict: &Dictionary) -> String {
    let effective = effective_font_dict(doc, dict);
    let raw = effective
        .get(b"BaseFont")
        .ok()
        .map(|o| resolve_ref(doc, o))
        .and_then(|o| {
            if let Object::Name(name) = o {
                Some(String::from_utf8_lossy(name).into_owned())
            } else {
                None
            }
        })
        .unwrap_or_default();
    let bytes = raw.as_bytes();
    if bytes.len() > 7 && bytes[6] == b'+' && bytes[..6].iter().all(|b| b.is_ascii_uppercase()) {
        raw[7..].to_string()
    } else {
        raw
    }
}

/// Advance widths for one font dictionary: the font's own `/Widths`
/// (codes from `/FirstChar`) when present, else its base-14 family
/// table. Type0 fonts take the family from their descendant.
fn font_widths_for_dict(doc: &lopdf::Document, dict: &Dictionary) -> FontWidths {
    let effective: &Dictionary = effective_font_dict(doc, dict);
    let base_font = effective
        .get(b"BaseFont")
        .ok()
        .map(|o| resolve_ref(doc, o))
        .and_then(|o| {
            if let Object::Name(name) = o {
                Some(String::from_utf8_lossy(name).into_owned())
            } else {
                None
            }
        })
        .unwrap_or_default();
    let face = base14_face_of(&base_font);
    // Start from the face's BUILT-IN encoding widths (Standard
    // for the text faces, the font-specific tables for
    // Symbol/ZapfDingbats, WinAnsi-keyed family table for any
    // other font) — a font with no /Encoding means exactly that
    // encoding. An explicit /Encoding then remaps from there.
    let mut widths = builtin_widths(face, builtin_encoding_of(&base_font));
    apply_font_encoding(doc, dict, effective, face, &mut widths);
    let first_char = effective
        .get(b"FirstChar")
        .ok()
        .map(|o| resolve_ref(doc, o))
        .map_or(0.0, num) as usize;
    if let Some(Object::Array(items)) = effective.get(b"Widths").ok().map(|o| resolve_ref(doc, o)) {
        for (i, item) in items.iter().enumerate() {
            let code = first_char + i;
            if code >= widths.len() {
                break;
            }
            let value = match resolve_ref(doc, item) {
                Object::Integer(v) => *v as f64,
                Object::Real(v) => f64::from(*v),
                _ => continue,
            };
            if value.is_finite() && value >= 0.0 {
                widths[code] = value;
            }
        }
    }
    widths
}

/// Name -> cloned object map for one resource category dictionary
/// (`/Font`, `/XObject`, ...), resolving the category reference.
fn resource_category_map(
    doc: &lopdf::Document,
    resources: &Object,
    category: &[u8],
) -> HashMap<Vec<u8>, Object> {
    let mut out = HashMap::new();
    let Object::Dictionary(res_dict) = resolve_ref(doc, resources) else {
        return out;
    };
    let Some(category_obj) = res_dict.get(category).ok() else {
        return out;
    };
    let Object::Dictionary(cat_dict) = resolve_ref(doc, category_obj) else {
        return out;
    };
    for (name, obj) in cat_dict.iter() {
        out.insert(name.clone(), obj.clone());
    }
    out
}

/// Resource-name -> advance-widths map for a resources object.
fn font_widths_map(doc: &lopdf::Document, resources: &Object) -> HashMap<Vec<u8>, FontWidths> {
    let mut out = HashMap::new();
    for (name, obj) in resource_category_map(doc, resources, b"Font") {
        let resolved = resolve_ref(doc, &obj);
        if let Object::Dictionary(font_dict) = resolved {
            out.insert(name, font_widths_for_dict(doc, font_dict));
        }
    }
    out
}

/// `/BaseFont`-name -> advance-widths map for a resources object,
/// for consumers that only know a span's font name. Resource names
/// are visited in sorted order so the result is deterministic when
/// two resources share a base font (the first wins).
fn font_widths_by_base_font(
    doc: &lopdf::Document,
    resources: &Object,
) -> HashMap<String, FontWidths> {
    let mut fonts: Vec<(Vec<u8>, Object)> = resource_category_map(doc, resources, b"Font")
        .into_iter()
        .collect();
    fonts.sort_by(|a, b| a.0.cmp(&b.0));
    let mut out = HashMap::new();
    for (_name, obj) in fonts {
        let resolved = resolve_ref(doc, &obj);
        if let Object::Dictionary(font_dict) = resolved {
            let base = base_font_name(doc, font_dict);
            if !base.is_empty() {
                out.entry(base)
                    .or_insert_with(|| font_widths_for_dict(doc, font_dict));
            }
        }
    }
    out
}

/// Advance width of `bytes` in thousandths of an em (Helvetica AFM,
/// the font the replacement text is drawn in).
fn removed_width_thousandths(bytes: &[u8]) -> f64 {
    bytes.iter().map(|&b| f64::from(helvetica_width(b))).sum()
}

/// Rewrite one text-showing op with the given concatenated-byte
/// ranges removed, preserving the advance width of the removed text
/// as `TJ` adjustments so following text keeps its position (in a
/// proportional font, blanking to spaces would narrow the line and
/// slide trailing text left under the paint rect).
///
/// Kept segments become `TJ` string parts; between segments across a
/// removed range a single integer adjustment is emitted whose
/// displacement (negative integer = advance, in thousandths of an
/// em) equals the removed glyph widths plus `Tc`/`Tw` on the removed
/// characters, on top of any original `TJ` adjustments that fell
/// inside the removed range. Original `TJ`
/// numbers inside kept regions are preserved verbatim. `'` expands
/// to `T*` + `TJ`; `"` expands to `Tw`/`Tc` + `T*` + `TJ`. The
/// adjustment is expressed in thousandths of an em, so it is
/// invariant under `Tz`: a viewer scales `TJ` numbers by the
/// horizontal scaling in effect at replay just as it scales glyph
/// advances, and the rewrite happens at the original operator.
fn transform_showing_op(
    op: &Operation,
    ranges_in: &[(usize, usize)],
    widths: &FontWidths,
    char_space: f64,
    word_space: f64,
    font_size: f64,
) -> Vec<Operation> {
    // Sort and merge overlapping/adjacent ranges.
    let mut ranges: Vec<(usize, usize)> = ranges_in.to_vec();
    ranges.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for range in ranges {
        match merged.last_mut() {
            Some(last) if range.0 <= last.1 => last.1 = last.1.max(range.1),
            _ => merged.push(range),
        }
    }

    // Flatten the operand into items in show order: string runs
    // (bytes + format) and TJ numbers (the whole object preserved).
    enum Item {
        Str(Vec<u8>, lopdf::StringFormat),
        Num(Object),
    }
    let mut items: Vec<Item> = Vec::new();
    if op.operator == "TJ" {
        if let Some(Object::Array(parts)) = op.operands.first() {
            for part in parts {
                match part {
                    Object::String(bytes, fmt) => {
                        items.push(Item::Str(bytes.clone(), *fmt));
                    }
                    Object::Integer(_) | Object::Real(_) => {
                        items.push(Item::Num(part.clone()));
                    }
                    _ => {}
                }
            }
        }
    } else if let Some(Object::String(bytes, fmt)) = op.operands.get(blank_operand_index(op)) {
        items.push(Item::Str(bytes.clone(), *fmt));
    }

    let empty_string = || Object::String(Vec::new(), lopdf::StringFormat::Literal);
    let mut parts: Vec<Object> = Vec::new();
    // Advance (thousandths of an em) owed to the next kept segment
    // because text was removed before it.
    let mut pending: Option<f64> = None;
    let mut offset = 0usize;
    let flush_pending = |parts: &mut Vec<Object>, pending: &mut Option<f64>| {
        if let Some(advance) = pending.take() {
            if parts.is_empty() {
                parts.push(empty_string());
            }
            parts.push(Object::Integer((-advance).round() as i64));
        }
    };
    for item in &items {
        match item {
            Item::Num(obj) => {
                // Displacement of a TJ number is -num thousandths.
                let in_or_adjacent_blank = merged.iter().any(|&(s, e)| offset >= s && offset <= e);
                if pending.is_some() || in_or_adjacent_blank {
                    *pending.get_or_insert(0.0) += -num(obj);
                } else {
                    parts.push(obj.clone());
                }
            }
            Item::Str(bytes, fmt) => {
                let seg_start = offset;
                let seg_end = offset + bytes.len();
                let mut cursor = seg_start;
                for &(rs, re) in &merged {
                    if re <= seg_start || rs >= seg_end {
                        continue;
                    }
                    if rs > cursor {
                        flush_pending(&mut parts, &mut pending);
                        parts.push(Object::String(
                            bytes[cursor - seg_start..rs - seg_start].to_vec(),
                            *fmt,
                        ));
                    }
                    let blank_lo = rs.max(seg_start);
                    let blank_hi = re.min(seg_end);
                    if blank_lo < blank_hi {
                        let removed = &bytes[blank_lo - seg_start..blank_hi - seg_start];
                        let mut segment_thousandths: f64 =
                            removed.iter().map(|&b| widths[usize::from(b)]).sum();
                        if font_size.is_finite() && font_size > 0.0 {
                            let spacing: f64 = removed
                                .iter()
                                .map(|&b| char_space + if b == b' ' { word_space } else { 0.0 })
                                .sum();
                            segment_thousandths += spacing * 1000.0 / font_size;
                        }
                        *pending.get_or_insert(0.0) += segment_thousandths;
                    }
                    cursor = cursor.max(re.min(seg_end));
                }
                if cursor < seg_end {
                    flush_pending(&mut parts, &mut pending);
                    parts.push(Object::String(bytes[cursor - seg_start..].to_vec(), *fmt));
                }
                offset = seg_end;
            }
        }
    }
    if pending.is_some() {
        // Trailing removal (or whole-string removal): bracket the
        // adjustment with empty strings so the advance still applies.
        if parts.is_empty() {
            parts.push(empty_string());
        }
        flush_pending(&mut parts, &mut pending);
        parts.push(empty_string());
    }

    let tj_op = Operation::new("TJ", vec![Object::Array(parts)]);
    match op.operator.as_str() {
        "'" => vec![Operation::new("T*", Vec::new()), tj_op],
        "\"" => {
            let mut ops = Vec::with_capacity(4);
            if let Some(aw) = op.operands.first() {
                ops.push(Operation::new("Tw", vec![aw.clone()]));
            }
            if let Some(ac) = op.operands.get(1) {
                ops.push(Operation::new("Tc", vec![ac.clone()]));
            }
            ops.push(Operation::new("T*", Vec::new()));
            ops.push(tj_op);
            ops
        }
        _ => vec![tj_op],
    }
}

fn blank_operand_index(op: &Operation) -> usize {
    if op.operator == "\"" {
        2
    } else {
        0
    }
}

/// Mutable graphics/text state threaded through one content scan.
struct ScanState {
    ctm: Matrix,
    stack: Vec<SavedState>,
    tm: Matrix,
    tlm: Matrix,
    font_size: f64,
    leading: f64,
    font_name: Vec<u8>,
    char_space: f64,
    word_space: f64,
    /// Horizontal scaling (`Tz`) as a percent (100 = unscaled).
    horiz_scale_percent: f64,
    /// Text rise (`Ts`); tracked so `q`/`Q` restore it with the
    /// rest of the text state (it does not move `Tm` advances).
    rise: f64,
}

/// Graphics/text state saved by `q` and restored by `Q`: the CTM
/// plus the whole text state (`Tc`, `Tw`, `Tz`, `TL`, `Ts`, font
/// and size). `Tm`/`Tlm` are text-object state, not graphics
/// state, so they are deliberately not saved — `BT` resets them.
#[derive(Clone)]
struct SavedState {
    ctm: Matrix,
    font_size: f64,
    leading: f64,
    font_name: Vec<u8>,
    char_space: f64,
    word_space: f64,
    horiz_scale_percent: f64,
    rise: f64,
}

impl ScanState {
    fn new(ctm: Matrix) -> Self {
        Self {
            ctm,
            stack: Vec::new(),
            tm: IDENTITY,
            tlm: IDENTITY,
            font_size: 0.0,
            leading: 0.0,
            font_name: Vec::new(),
            char_space: 0.0,
            word_space: 0.0,
            horiz_scale_percent: 100.0,
            rise: 0.0,
        }
    }

    fn save(&self) -> SavedState {
        SavedState {
            ctm: self.ctm,
            font_size: self.font_size,
            leading: self.leading,
            font_name: self.font_name.clone(),
            char_space: self.char_space,
            word_space: self.word_space,
            horiz_scale_percent: self.horiz_scale_percent,
            rise: self.rise,
        }
    }

    fn restore(&mut self, saved: SavedState) {
        self.ctm = saved.ctm;
        self.font_size = saved.font_size;
        self.leading = saved.leading;
        self.font_name = saved.font_name;
        self.char_space = saved.char_space;
        self.word_space = saved.word_space;
        self.horiz_scale_percent = saved.horiz_scale_percent;
        self.rise = saved.rise;
    }

    /// `Tz` in effect as a factor (1.0 = 100%).
    fn horiz_scale(&self) -> f64 {
        self.horiz_scale_percent / 100.0
    }

    fn widths(&self, fonts: &HashMap<Vec<u8>, FontWidths>) -> FontWidths {
        fonts
            .get(&self.font_name)
            .copied()
            .unwrap_or_else(helvetica_widths)
    }
}

/// Strictly decode one stream's content under the crate's panic
/// guard (N8): decompression and `decode_strict` both run inside
/// `catch_unwind`, so a crafted inline image (missing keys lopdf
/// unwraps) becomes [`ContentDecodeFailure::Panic`] instead of
/// aborting the process. Ordinary failures stay
/// [`ContentDecodeFailure::Error`] for callers that skip the
/// stream.
fn decode_stream_guarded(stream: &lopdf::Stream) -> Result<Content, ContentDecodeFailure> {
    let bytes = guard_content_parse(|| stream.decompressed_content())?;
    decode_content_guarded(&bytes, true)
}

/// Scan decoded page streams for text-showing ops, tracking
/// CTM/Tm/Tlm, the current font (for `/Widths`), `Tc`/`Tw`/`Tz`,
/// and the `q`/`Q` save/restore of the whole text state.
/// `Do` invocations of Form XObjects are scanned recursively
/// (depth- and budget-capped) with a fresh text state and the
/// form's `/Matrix` composed onto the invoker CTM, so form-located
/// text can be told apart from page text; those hits are flagged
/// `in_form` and never blanked via the page streams.
fn scan_shown_text(
    doc: &lopdf::Document,
    contents: &[Content],
    resources: Option<&Object>,
    out: &mut Vec<ShownText>,
    budget: &mut usize,
) -> Result<(), ContentDecodeFailure> {
    let fonts = resources.map_or_else(HashMap::new, |r| font_widths_map(doc, r));
    let xobjects =
        resources.map_or_else(HashMap::new, |r| resource_category_map(doc, r, b"XObject"));
    let mut state = ScanState::new(IDENTITY);
    for (stream_idx, content) in contents.iter().enumerate() {
        scan_ops(
            doc,
            stream_idx,
            &content.operations,
            &fonts,
            &xobjects,
            resources,
            false,
            0,
            budget,
            &mut state,
            out,
        )?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn scan_ops(
    doc: &lopdf::Document,
    stream_idx: usize,
    operations: &[Operation],
    fonts: &HashMap<Vec<u8>, FontWidths>,
    xobjects: &HashMap<Vec<u8>, Object>,
    resources: Option<&Object>,
    in_form: bool,
    depth: usize,
    budget: &mut usize,
    state: &mut ScanState,
    out: &mut Vec<ShownText>,
) -> Result<(), ContentDecodeFailure> {
    for (op_index, op) in operations.iter().enumerate() {
        match op.operator.as_str() {
            // `q`/`Q` save and restore the whole graphics state,
            // which includes the text state: a Tc/Tw/Tz/font set
            // inside the pair must not leak into later text.
            "q" => {
                let saved = state.save();
                state.stack.push(saved);
            }
            "Q" => {
                if let Some(saved) = state.stack.pop() {
                    state.restore(saved);
                }
            }
            "cm" if op.operands.len() >= 6 => {
                let m = [
                    num(&op.operands[0]),
                    num(&op.operands[1]),
                    num(&op.operands[2]),
                    num(&op.operands[3]),
                    num(&op.operands[4]),
                    num(&op.operands[5]),
                ];
                state.ctm = concat(&state.ctm, &m);
            }
            "BT" => {
                state.tm = IDENTITY;
                state.tlm = IDENTITY;
            }
            "Tf" if op.operands.len() >= 2 => {
                if let Object::Name(name) = &op.operands[0] {
                    state.font_name = name.clone();
                }
                state.font_size = num(&op.operands[1]);
            }
            "Tc" if !op.operands.is_empty() => {
                state.char_space = num(&op.operands[0]);
            }
            "Tw" if !op.operands.is_empty() => {
                state.word_space = num(&op.operands[0]);
            }
            "TL" if !op.operands.is_empty() => {
                state.leading = num(&op.operands[0]);
            }
            "Tz" if !op.operands.is_empty() => {
                state.horiz_scale_percent = num(&op.operands[0]);
            }
            "Ts" if !op.operands.is_empty() => {
                state.rise = num(&op.operands[0]);
            }
            "Tm" if op.operands.len() >= 6 => {
                state.tm = [
                    num(&op.operands[0]),
                    num(&op.operands[1]),
                    num(&op.operands[2]),
                    num(&op.operands[3]),
                    num(&op.operands[4]),
                    num(&op.operands[5]),
                ];
                state.tlm = state.tm;
            }
            "Td" | "TD" if op.operands.len() >= 2 => {
                if op.operator == "TD" {
                    state.leading = -num(&op.operands[1]);
                }
                state.tlm = concat(
                    &state.tlm,
                    &translate(num(&op.operands[0]), num(&op.operands[1])),
                );
                state.tm = state.tlm;
            }
            "T*" => {
                state.tlm = concat(&state.tlm, &translate(0.0, -state.leading));
                state.tm = state.tlm;
            }
            "'" | "\"" => {
                if op.operator == "\"" && op.operands.len() >= 2 {
                    // `"` sets word/char spacing from its operands
                    // before showing its string: apply them first so
                    // the recorded hit (widths/Tc/Tw for the removed
                    // characters) and every later op see the spacing
                    // actually in effect.
                    state.word_space = num(&op.operands[0]);
                    state.char_space = num(&op.operands[1]);
                }
                state.tlm = concat(&state.tlm, &translate(0.0, -state.leading));
                state.tm = state.tlm;
                record_shown(out, stream_idx, op_index, op, state, in_form, fonts);
                advance(state, op, fonts);
            }
            "Tj" | "TJ" => {
                record_shown(out, stream_idx, op_index, op, state, in_form, fonts);
                advance(state, op, fonts);
            }
            "Do" if !op.operands.is_empty() => {
                scan_form_xobject(doc, op, &state.ctm, xobjects, resources, depth, budget, out)?;
            }
            _ => {}
        }
    }
    Ok(())
}

/// Scan one Form XObject invoked by `Do` (see `scan_shown_text`).
/// Image XObjects and undecodable forms are skipped; the invoker's
/// text state is untouched (a form executes in its own state). A
/// lopdf panic over the form's crafted bytes (N8) propagates as
/// [`ContentDecodeFailure::Panic`] so the caller surfaces a typed
/// parse error instead of dying inside the parser.
#[allow(clippy::too_many_arguments)]
fn scan_form_xobject(
    doc: &lopdf::Document,
    op: &Operation,
    invoker_ctm: &Matrix,
    xobjects: &HashMap<Vec<u8>, Object>,
    resources: Option<&Object>,
    depth: usize,
    budget: &mut usize,
    out: &mut Vec<ShownText>,
) -> Result<(), ContentDecodeFailure> {
    if depth >= MAX_FORM_DEPTH || *budget == 0 {
        return Ok(());
    }
    let Some(Object::Name(name)) = op.operands.first() else {
        return Ok(());
    };
    let Some(obj) = xobjects.get(name) else {
        return Ok(());
    };
    let Object::Stream(stream) = resolve_ref(doc, obj) else {
        return Ok(());
    };
    let is_form = matches!(
        stream.dict.get(b"Subtype").ok().map(|o| resolve_ref(doc, o)),
        Some(Object::Name(subtype)) if subtype.as_slice() == b"Form"
    );
    if !is_form {
        return Ok(());
    }
    // The attempt itself consumes budget, before any decode: a form
    // that fails to decode (corrupt filter / unparseable content)
    // must not be re-attemptable unboundedly via repeated `Do`s.
    *budget -= 1;
    let matrix = match stream.dict.get(b"Matrix").ok().map(|o| resolve_ref(doc, o)) {
        Some(Object::Array(items)) if items.len() >= 6 => [
            num(&items[0]),
            num(&items[1]),
            num(&items[2]),
            num(&items[3]),
            num(&items[4]),
            num(&items[5]),
        ],
        _ => IDENTITY,
    };
    let content = match decode_stream_guarded(stream) {
        Ok(content) => content,
        // Ordinary decode/decompress failure: skip this form, as
        // before. A lopdf panic over crafted bytes (N8) propagates.
        Err(ContentDecodeFailure::Error(_)) => return Ok(()),
        Err(failure) => return Err(failure),
    };
    let form_resources: Option<Object> = stream
        .dict
        .get(b"Resources")
        .ok()
        .cloned()
        .or_else(|| resources.cloned());
    let fonts = form_resources
        .as_ref()
        .map_or_else(HashMap::new, |r| font_widths_map(doc, r));
    let nested_xobjects = form_resources
        .as_ref()
        .map_or_else(HashMap::new, |r| resource_category_map(doc, r, b"XObject"));
    let mut form_state = ScanState::new(concat(invoker_ctm, &matrix));
    scan_ops(
        doc,
        usize::MAX,
        &content.operations,
        &fonts,
        &nested_xobjects,
        form_resources.as_ref(),
        true,
        depth + 1,
        budget,
        &mut form_state,
        out,
    )
}

fn shown_bytes(op: &Operation) -> Vec<u8> {
    let Some(operand) = op.operands.get(blank_operand_index(op)) else {
        return Vec::new();
    };
    match operand {
        Object::String(bytes, _) => bytes.clone(),
        Object::Array(parts) => parts
            .iter()
            .filter_map(|p| {
                if let Object::String(bytes, _) = p {
                    Some(bytes.as_slice())
                } else {
                    None
                }
            })
            .flatten()
            .copied()
            .collect(),
        _ => Vec::new(),
    }
}

/// `TJ` number displacements of an operator: (byte offset,
/// text-space displacement in points) in show order.
fn tj_displacements(op: &Operation, font_size: f64, horiz_scale: f64) -> Vec<(usize, f64)> {
    let mut out = Vec::new();
    if op.operator != "TJ" {
        return out;
    }
    let Some(Object::Array(parts)) = op.operands.first() else {
        return out;
    };
    let mut offset = 0usize;
    for part in parts {
        match part {
            Object::String(bytes, _) => offset += bytes.len(),
            Object::Integer(_) | Object::Real(_) => {
                out.push((offset, -num(part) / 1000.0 * font_size * horiz_scale));
            }
            _ => {}
        }
    }
    out
}

fn shown_advance(
    op: &Operation,
    font_size: f64,
    widths: &FontWidths,
    char_space: f64,
    word_space: f64,
    horiz_scale: f64,
) -> f64 {
    let mut advance = 0.0;
    if op.operator == "TJ" {
        if let Some(Object::Array(parts)) = op.operands.first() {
            for part in parts {
                match part {
                    Object::String(bytes, _) => {
                        for &b in bytes {
                            advance += byte_advance_text_space(
                                b,
                                widths,
                                font_size,
                                char_space,
                                word_space,
                                horiz_scale,
                            );
                        }
                    }
                    Object::Integer(_) | Object::Real(_) => {
                        advance -= num(part) / 1000.0 * font_size * horiz_scale;
                    }
                    _ => {}
                }
            }
            return advance;
        }
    }
    for b in shown_bytes(op) {
        advance +=
            byte_advance_text_space(b, widths, font_size, char_space, word_space, horiz_scale);
    }
    advance
}

fn record_shown(
    out: &mut Vec<ShownText>,
    stream: usize,
    op_index: usize,
    op: &Operation,
    state: &ScanState,
    in_form: bool,
    fonts: &HashMap<Vec<u8>, FontWidths>,
) {
    let bytes = shown_bytes(op);
    if bytes.is_empty() {
        return;
    }
    let (ox, oy) = apply(&state.tm, 0.0, 0.0);
    let origin = apply(&state.ctm, ox, oy);
    let ctm = &state.ctm;
    let tm = &state.tm;
    // Effective linear part: CTM ∘ Tm (same composition as the origin).
    let linear = [
        ctm[0] * tm[0] + ctm[2] * tm[1],
        ctm[1] * tm[0] + ctm[3] * tm[1],
        ctm[0] * tm[2] + ctm[2] * tm[3],
        ctm[1] * tm[2] + ctm[3] * tm[3],
    ];
    out.push(ShownText {
        stream,
        op_index,
        bytes,
        origin,
        font_size: state.font_size,
        linear,
        in_form,
        widths: state.widths(fonts),
        char_space: state.char_space,
        word_space: state.word_space,
        horiz_scale: state.horiz_scale(),
        tj: tj_displacements(op, state.font_size, state.horiz_scale()),
    });
}

fn advance(state: &mut ScanState, op: &Operation, fonts: &HashMap<Vec<u8>, FontWidths>) {
    let widths = state.widths(fonts);
    let adv = shown_advance(
        op,
        state.font_size,
        &widths,
        state.char_space,
        state.word_space,
        state.horiz_scale(),
    );
    state.tm = concat(&state.tm, &translate(adv, 0.0));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_path(tag: &str) -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "razorpdf-textops-{tag}-{}-{n}.pdf",
            std::process::id()
        ))
    }

    fn write_pdf(tag: &str, bytes: &[u8]) -> PathBuf {
        let path = temp_path(tag);
        std::fs::write(&path, bytes).expect("write fixture");
        path
    }

    fn extracted(path: &Path) -> String {
        let bytes = std::fs::read(path).expect("read output");
        let pages = razorpdf_core::extractor::extract_document(&bytes, &path.to_string_lossy())
            .expect("extract output");
        pages
            .iter()
            .flat_map(|p| p.spans.iter().map(|s| s.text.as_str()))
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn rule(find: &str, replace: &str) -> TextRule {
        TextRule {
            find: find.to_string(),
            replace: replace.to_string(),
        }
    }

    #[test]
    fn replace_draft_with_final_reparses_without_draft() {
        let src = write_pdf(
            "draft-src",
            &razorpdf_core::test_fixtures::draft_status_pdf(),
        );
        let before = std::fs::read(&src).expect("read src");
        assert!(
            extracted(&src).contains("DRAFT"),
            "fixture must contain DRAFT"
        );
        let out = temp_path("draft-out");
        let report = replace_text(&src, &out, &[rule("DRAFT", "FINAL")], None).expect("replace");
        assert_eq!(report.replaced.len(), 1, "{report:?}");
        assert_eq!(report.replaced[0].page, 1);
        assert!(report.overflowed.is_empty(), "{report:?}");
        assert!(report.skipped.is_empty(), "{report:?}");
        let text = extracted(&out);
        assert!(text.contains("FINAL"), "output text: {text}");
        assert!(
            !text.contains("DRAFT"),
            "output text still has DRAFT: {text}"
        );
        assert!(text.contains("Body text stays unchanged."), "{text}");
        assert_eq!(
            std::fs::read(&src).expect("reread src"),
            before,
            "input file must be unchanged"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn long_replacement_overflows_and_leaves_original() {
        let src = write_pdf(
            "overflow-src",
            &razorpdf_core::test_fixtures::draft_status_pdf(),
        );
        let out = temp_path("overflow-out");
        let long = "X".repeat(200);
        let report = replace_text(&src, &out, &[rule("DRAFT", &long)], None).expect("replace");
        assert!(report.replaced.is_empty(), "{report:?}");
        assert_eq!(report.overflowed.len(), 1, "{report:?}");
        assert_eq!(report.overflowed[0].font_size, MIN_FONT_SIZE);
        assert!(
            report.overflowed[0].required_width
                > report.overflowed[0].bbox[2] - report.overflowed[0].bbox[0],
            "{report:?}"
        );
        let text = extracted(&out);
        assert!(text.contains("DRAFT"), "original must remain: {text}");
        assert!(!text.contains(&long), "{text}");
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn explicit_font_size_overflow_is_reported() {
        let src = write_pdf(
            "bigfont-src",
            &razorpdf_core::test_fixtures::draft_status_pdf(),
        );
        let out = temp_path("bigfont-out");
        let options = ReplaceTextOptions {
            font_size: Some(72.0),
            ..ReplaceTextOptions::default()
        };
        let report =
            replace_text_with_options(&src, &out, &[rule("DRAFT", "FINAL")], Some("1"), &options)
                .expect("replace");
        assert!(report.replaced.is_empty(), "{report:?}");
        assert_eq!(report.overflowed.len(), 1, "{report:?}");
        assert_eq!(report.overflowed[0].font_size, 72.0);
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn rotated_run_is_skipped_with_reason() {
        let src = write_pdf(
            "rotated-src",
            &razorpdf_core::test_fixtures::rotated_draft_pdf(),
        );
        assert!(
            extracted(&src).contains("DRAFT"),
            "fixture must extract DRAFT: {}",
            extracted(&src)
        );
        let out = temp_path("rotated-out");
        let report = replace_text(&src, &out, &[rule("DRAFT", "FINAL")], None).expect("replace");
        assert!(report.replaced.is_empty(), "{report:?}");
        assert_eq!(report.skipped.len(), 1, "{report:?}");
        assert!(report.skipped[0].reason.contains("rotated"), "{report:?}");
        let text = extracted(&out);
        assert!(text.contains("DRAFT"), "rotated original untouched: {text}");
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn multi_span_match_is_skipped_with_reason() {
        let src = write_pdf(
            "split-src",
            &razorpdf_core::test_fixtures::split_draft_pdf(),
        );
        let joined = extracted(&src);
        assert!(joined.contains("DR"), "{joined}");
        assert!(joined.contains("AFT"), "{joined}");
        let out = temp_path("split-out");
        let report = replace_text(&src, &out, &[rule("DRAFT", "FINAL")], None).expect("replace");
        assert!(report.replaced.is_empty(), "{report:?}");
        assert!(
            report.skipped.iter().any(|s| s.reason.contains("multiple")),
            "{report:?}"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn empty_find_and_no_rules_are_errors() {
        let src = write_pdf(
            "badrule-src",
            &razorpdf_core::test_fixtures::draft_status_pdf(),
        );
        let out = temp_path("badrule-out");
        let err = replace_text(&src, &out, &[], None).expect_err("no rules");
        assert!(matches!(err, EditError::InvalidTextRule { .. }), "{err:?}");
        let err = replace_text(&src, &out, &[rule("", "X")], None).expect_err("empty find");
        assert!(err.to_string().contains("empty"), "{err}");
        assert!(!out.exists());
        let _ = std::fs::remove_file(&src);
    }

    #[test]
    fn rotated_45_and_180_runs_are_skipped_and_untouched() {
        let cases: [(&str, Vec<u8>); 2] = [
            ("rot45", razorpdf_core::test_fixtures::rotated45_draft_pdf()),
            (
                "rot180",
                razorpdf_core::test_fixtures::rotated180_draft_pdf(),
            ),
        ];
        for (tag, bytes) in cases {
            let src = write_pdf(&format!("{tag}-src"), &bytes);
            let before_extract = extracted(&src);
            assert!(
                before_extract.contains("DRAFT"),
                "{tag} fixture must extract DRAFT: {before_extract}"
            );
            let out = temp_path(&format!("{tag}-out"));
            let report = replace_text(&src, &out, &[rule("DRAFT", "FINAL")], None)
                .unwrap_or_else(|e| panic!("{tag} replace must succeed as skip: {e}"));
            assert!(report.replaced.is_empty(), "{tag}: {report:?}");
            assert_eq!(report.skipped.len(), 1, "{tag}: {report:?}");
            assert!(
                report.skipped[0].reason.contains("rotated"),
                "{tag}: {}",
                report.skipped[0].reason
            );
            let text = extracted(&out);
            assert!(text.contains("DRAFT"), "{tag} original untouched: {text}");
            assert!(!text.contains("FINAL"), "{tag}: {text}");
            let _ = std::fs::remove_file(&src);
            let _ = std::fs::remove_file(&out);
        }
    }

    #[test]
    fn non_winansi_replacement_is_rejected_before_writing() {
        let src = write_pdf(
            "snowman-src",
            &razorpdf_core::test_fixtures::draft_status_pdf(),
        );
        let out = temp_path("snowman-out");
        let err = replace_text(&src, &out, &[rule("DRAFT", "\u{2603}")], None)
            .expect_err("snowman replacement must be rejected");
        assert!(matches!(err, EditError::InvalidTextRule { .. }), "{err:?}");
        let msg = err.to_string();
        assert!(
            msg.contains('\u{2603}') || msg.contains("2603"),
            "error must name the offending char/code point: {msg}"
        );
        assert!(!out.exists(), "no output must be written on rejection");
        let _ = std::fs::remove_file(&src);
    }

    #[test]
    fn winansi_non_ascii_replacement_elan_succeeds() {
        let src = write_pdf(
            "elan-src",
            &razorpdf_core::test_fixtures::draft_status_pdf(),
        );
        assert!(extracted(&src).contains("DRAFT"));
        let out = temp_path("elan-out");
        let report = replace_text(&src, &out, &[rule("DRAFT", "\u{e9}lan")], None)
            .expect("e-acute replacement is WinAnsi-representable");
        assert_eq!(report.replaced.len(), 1, "{report:?}");
        let text = extracted(&out);
        assert!(text.contains("\u{e9}lan"), "output text: {text}");
        assert!(!text.contains("DRAFT"), "output text: {text}");
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn encrypted_input_names_encrypted_not_no_pages() {
        let src = write_pdf(
            "enc-replace-src",
            &razorpdf_core::test_fixtures::draft_status_pdf(),
        );
        let enc = temp_path("enc-replace-input");
        crate::encrypt(&src, &enc, &"u".repeat(10), &"o".repeat(10)).expect("encrypt fixture");
        let out = temp_path("enc-replace-out");
        let err = replace_text(&enc, &out, &[rule("DRAFT", "FINAL")], None)
            .expect_err("encrypted input must fail");
        assert!(matches!(err, EditError::Encrypted { .. }), "{err:?}");
        let msg = err.to_string();
        assert!(msg.contains("encrypted"), "{msg}");
        assert!(msg.contains("decrypt"), "{msg}");
        assert!(
            !out.exists(),
            "no output must be written for encrypted input"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&enc);
    }

    #[test]
    fn page_spec_limits_replacement_to_selected_pages() {
        let src = write_pdf(
            "pagespec-src",
            &razorpdf_core::test_fixtures::draft_status_pdf(),
        );
        let out = temp_path("pagespec-out");
        let report =
            replace_text(&src, &out, &[rule("DRAFT", "FINAL")], Some("1")).expect("replace");
        assert_eq!(report.replaced.len(), 1);
        let err =
            replace_text(&src, &out, &[rule("DRAFT", "FINAL")], Some("9")).expect_err("bad page");
        assert!(err.to_string().contains('9'), "{err}");
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    // --- 0.4.1 fix B reproduction fixtures (built inline, not via core) ---

    fn span_texts(path: &Path) -> Vec<String> {
        let bytes = std::fs::read(path).expect("read output");
        let pages = razorpdf_core::extractor::extract_document(&bytes, &path.to_string_lossy())
            .expect("extract output");
        pages
            .iter()
            .flat_map(|p| p.spans.iter().map(|s| s.text.clone()))
            .collect()
    }

    fn build_custom_pdf(
        content: &[u8],
        media_box: Option<[i64; 4]>,
        inherited_box: bool,
    ) -> Vec<u8> {
        let mut doc = lopdf::Document::with_version("1.7");
        let mut font = lopdf::Dictionary::new();
        font.set("Type", Object::Name(b"Font".to_vec()));
        font.set("Subtype", Object::Name(b"Type1".to_vec()));
        font.set("BaseFont", Object::Name(b"Helvetica".to_vec()));
        let font_id = doc.add_object(Object::Dictionary(font));
        let mut font_map = lopdf::Dictionary::new();
        font_map.set("F1", Object::Reference(font_id));
        let mut resources = lopdf::Dictionary::new();
        resources.set("Font", Object::Dictionary(font_map));

        let content_id = doc.add_object(Object::Stream(lopdf::Stream::new(
            lopdf::Dictionary::new(),
            content.to_vec(),
        )));

        let mut pages_node = lopdf::Dictionary::new();
        pages_node.set("Type", Object::Name(b"Pages".to_vec()));
        pages_node.set("Count", Object::Integer(1));
        if inherited_box {
            if let Some(b) = media_box {
                pages_node.set(
                    "MediaBox",
                    Object::Array(b.iter().map(|v| Object::Integer(*v)).collect()),
                );
            }
        }
        let pages_id = doc.add_object(Object::Dictionary(pages_node));

        let mut page = lopdf::Dictionary::new();
        page.set("Type", Object::Name(b"Page".to_vec()));
        page.set("Parent", Object::Reference(pages_id));
        page.set("Contents", Object::Reference(content_id));
        page.set("Resources", Object::Dictionary(resources));
        if !inherited_box {
            let b = media_box.unwrap_or([0, 0, 612, 792]);
            page.set(
                "MediaBox",
                Object::Array(b.iter().map(|v| Object::Integer(*v)).collect()),
            );
        }
        let page_id = doc.add_object(Object::Dictionary(page));
        if let Ok(Object::Dictionary(node)) = doc.get_object_mut(pages_id) {
            node.set("Kids", Object::Array(vec![Object::Reference(page_id)]));
        }
        let mut catalog = lopdf::Dictionary::new();
        catalog.set("Type", Object::Name(b"Catalog".to_vec()));
        catalog.set("Pages", Object::Reference(pages_id));
        let catalog_id = doc.add_object(Object::Dictionary(catalog));
        doc.trailer.set("Root", Object::Reference(catalog_id));
        let mut buf = Vec::new();
        doc.save_to(&mut buf).expect("build custom pdf");
        buf
    }

    fn all_page_content(path: &Path) -> Vec<u8> {
        let doc = lopdf::Document::load(path).expect("reload output");
        let page_id = *doc.get_pages().get(&1).expect("page 1");
        let mut out = Vec::new();
        let collect = |obj: &Object, out: &mut Vec<u8>| match obj {
            Object::Reference(id) => {
                if let Ok(Object::Stream(s)) = doc.get_object(*id) {
                    out.extend_from_slice(&s.decompressed_content().expect("decompress"));
                    out.push(b'\n');
                }
            }
            Object::Stream(s) => {
                out.extend_from_slice(&s.decompressed_content().expect("decompress"));
                out.push(b'\n');
            }
            Object::Array(items) => {
                for item in items {
                    if let Object::Reference(id) = item {
                        if let Ok(Object::Stream(s)) = doc.get_object(*id) {
                            out.extend_from_slice(&s.decompressed_content().expect("decompress"));
                            out.push(b'\n');
                        }
                    }
                }
            }
            _ => {}
        };
        let contents = doc
            .get_dictionary(page_id)
            .expect("page dict")
            .get(b"Contents")
            .expect("contents")
            .clone();
        collect(&contents, &mut out);
        out
    }

    fn tm_before_text(path: &Path, needle: &[u8]) -> (f64, f64) {
        let bytes = all_page_content(path);
        let content = Content::decode_strict(&bytes).expect("decode output content");
        let mut tm = [0.0_f64; 6];
        for op in &content.operations {
            if op.operator == "Tm" && op.operands.len() >= 6 {
                for (i, o) in op.operands.iter().enumerate() {
                    tm[i] = num(o);
                }
            }
            if (op.operator == "Tj" || op.operator == "TJ") && !shown_bytes(op).is_empty() {
                let shown = shown_bytes(op);
                if shown.windows(needle.len()).any(|w| w == needle) {
                    return (tm[4], tm[5]);
                }
            }
        }
        panic!("no shown text containing {needle:?} in output content");
    }

    #[test]
    fn five_identical_lines_each_claims_its_own_occurrence() {
        // D3: same word at same x on 5 consecutive lines (12pt, 14.4pt
        // leading). Each candidate must claim its NEAREST hit; a
        // first-hit-within-tolerance locator blanks row 1 for row 2
        // and leaves row 2's text extractable under the paint rect.
        let mut content = String::new();
        for i in 0..5 {
            let y_top = 100.0 + f64::from(i) * 14.4;
            let baseline = 792.0 - y_top - 12.0;
            content.push_str(&format!(
                "BT /F1 12 Tf 1 0 0 1 72 {baseline:.2} Tm (DRAFT line{i}) Tj ET\n"
            ));
        }
        let src = write_pdf("d3-src", &build_custom_pdf(content.as_bytes(), None, false));
        let before = span_texts(&src);
        assert_eq!(before.len(), 5, "fixture spans: {before:?}");
        assert!(before.iter().all(|s| s.contains("DRAFT")), "{before:?}");
        let out = temp_path("d3-out");
        let report = replace_text(&src, &out, &[rule("DRAFT", "FINAL")], None).expect("replace");
        assert_eq!(report.replaced.len(), 5, "{report:?}");
        assert!(report.skipped.is_empty(), "{report:?}");
        let after = span_texts(&out);
        assert!(
            after.iter().all(|s| !s.contains("DRAFT")),
            "no original DRAFT may remain extractable: {after:?}"
        );
        for i in 0..5 {
            assert!(
                after
                    .iter()
                    .filter(|s| s.contains(&format!("line{i}")))
                    .count()
                    == 1,
                "line{i} suffix must survive exactly once: {after:?}"
            );
        }
        assert!(
            after.iter().filter(|s| s.contains("FINAL")).count() >= 5,
            "drawn FINAL replacements missing: {after:?}"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn inline_image_streams_are_skipped_intact() {
        // D4: both an unfiltered inline image (lopdf re-encodes it as a
        // stream object) and a filtered one (lopdf drops it to a bare
        // `BI`) must survive: the page is skipped with a reason and the
        // original content is byte-preserved, not corrupted.
        let text_op = b"BT /F1 14 Tf 1 0 0 1 72 652 Tm (Status: DRAFT) Tj ET\n";
        let mut unfiltered: Vec<u8> = Vec::new();
        unfiltered.extend_from_slice(b"q 100 0 0 100 72 500 cm BI /W 2 /H 2 /CS /RGB /BPC 8\nID\n");
        unfiltered.extend_from_slice(&[1_u8, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]);
        unfiltered.extend_from_slice(b"\nEI Q\n");
        unfiltered.extend_from_slice(text_op);

        let mut filtered: Vec<u8> = Vec::new();
        filtered.extend_from_slice(
            b"q 100 0 0 100 72 500 cm BI /W 2 /H 2 /CS /RGB /BPC 8 /F /AHx\nID\n0102030405060708090A0B0C>\nEI Q\n",
        );
        filtered.extend_from_slice(text_op);

        for (tag, content) in [("unfiltered", unfiltered), ("filtered", filtered)] {
            let src = write_pdf(
                &format!("d4-{tag}-src"),
                &build_custom_pdf(&content, None, false),
            );
            assert!(
                extracted(&src).contains("DRAFT"),
                "{tag} fixture must extract DRAFT: {}",
                extracted(&src)
            );
            let out = temp_path(&format!("d4-{tag}-out"));
            let report =
                replace_text(&src, &out, &[rule("DRAFT", "FINAL")], None).expect("replace");
            assert!(report.replaced.is_empty(), "{tag}: {report:?}");
            assert_eq!(report.skipped.len(), 1, "{tag}: {report:?}");
            assert!(
                report.skipped[0].reason.contains("inline image"),
                "{tag}: {}",
                report.skipped[0].reason
            );
            let bytes = all_page_content(&out);
            assert!(
                bytes.windows(2).any(|w| w == b"BI") && bytes.windows(2).any(|w| w == b"EI"),
                "{tag}: inline image operators lost in output content: {:?}",
                String::from_utf8_lossy(&bytes)
            );
            assert!(
                bytes.windows(3).any(|w| w == b"/W "),
                "{tag}: inline image dict lost: {:?}",
                String::from_utf8_lossy(&bytes)
            );
            let text = extracted(&out);
            assert!(text.contains("DRAFT"), "{tag}: original untouched: {text}");
            let _ = std::fs::remove_file(&src);
            let _ = std::fs::remove_file(&out);
        }
    }

    #[test]
    fn mid_line_replacement_preserves_trailing_position_via_tj() {
        // D5: `(Status: DRAFT version 2)` at 14pt. Helvetica AFM widths
        // (1000ths em, hand-derived): D=722 R=722 A=667 F=611 T=611,
        // sum 3333. The blanked segment must become a TJ adjustment of
        // -3333 (negative = advance) between the kept segments so
        // "version" does not slide left under the rect (5 spaces would
        // be only 1390 thousandths wide).
        let content = b"BT /F1 14 Tf 1 0 0 1 72 652 Tm (Status: DRAFT version 2) Tj ET\n".to_vec();
        let src = write_pdf("d5-src", &build_custom_pdf(&content, None, false));
        assert!(extracted(&src).contains("DRAFT"));
        let out = temp_path("d5-out");
        let report = replace_text(&src, &out, &[rule("DRAFT", "FINAL")], None).expect("replace");
        assert_eq!(report.replaced.len(), 1, "{report:?}");
        let bytes = all_page_content(&out);
        let parsed = Content::decode_strict(&bytes).expect("decode output content");
        let mut found: Option<Vec<Object>> = None;
        for op in &parsed.operations {
            if op.operator == "TJ" {
                let joined = shown_bytes(op);
                if joined.windows(7).any(|w| w == b"version") {
                    found = op.operands.first().and_then(|o| {
                        if let Object::Array(parts) = o {
                            Some(parts.clone())
                        } else {
                            None
                        }
                    });
                }
            }
        }
        let parts = found.expect("TJ op containing 'version' with preserved adjustment");
        let rendered: Vec<String> = parts
            .iter()
            .map(|p| match p {
                Object::String(b, _) => String::from_utf8_lossy(b).into_owned(),
                Object::Integer(v) => format!("<{v}>"),
                Object::Real(v) => format!("<{v}>"),
                other => format!("<{other:?}>"),
            })
            .collect();
        assert_eq!(
            rendered,
            vec![
                "Status: ".to_string(),
                "<-3333>".to_string(),
                " version 2".to_string()
            ],
            "TJ parts must preserve the removed advance width"
        );
        let text = extracted(&out);
        assert!(text.contains("version 2"), "{text}");
        assert!(text.contains("Status:"), "{text}");
        assert!(text.contains("FINAL"), "{text}");
        assert!(!text.contains("DRAFT"), "{text}");
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn non_zero_mediabox_origin_places_replacement_on_original_baseline() {
        // D18: MediaBox [50 100 662 892] (origin x=50, top=892, height
        // 792). Original baseline at PDF y=752, x=122 (=50+72). The
        // drawn replacement Tm must be (122, 752), not (72, 652)-style
        // origin-assuming coordinates. Inherited-box variant included.
        for (tag, inherited) in [("direct", false), ("inherited", true)] {
            let content = b"BT /F1 14 Tf 1 0 0 1 122 752 Tm (Status: DRAFT) Tj ET\n".to_vec();
            let src = write_pdf(
                &format!("d18-{tag}-src"),
                &build_custom_pdf(&content, Some([50, 100, 662, 892]), inherited),
            );
            assert!(
                extracted(&src).contains("DRAFT"),
                "{tag} fixture must extract DRAFT: {}",
                extracted(&src)
            );
            let out = temp_path(&format!("d18-{tag}-out"));
            let report =
                replace_text(&src, &out, &[rule("DRAFT", "FINAL")], None).expect("replace");
            assert_eq!(report.replaced.len(), 1, "{tag}: {report:?}");
            let (x, y) = tm_before_text(&out, b"FINAL");
            // "DRAFT" starts after "Status: " at its real Helvetica
            // width (8 glyphs = 3391 thousandths * 14pt = 47.474pt)
            // from the line start at PDF x=122, so the replacement
            // Tm x is 169.474, baseline 752. (The old 0.55em estimate
            // placed it at 183.6, over the following text.)
            assert!(
                (x - 169.474).abs() < 0.5 && (y - 752.0).abs() < 0.5,
                "{tag}: replacement Tm must map to DRAFT start (169.474, 752), got ({x}, {y})"
            );
            let (ox, oy) = tm_before_text(&out, b"Status:");
            assert!(
                (ox - 122.0).abs() < 0.5 && (oy - 752.0).abs() < 0.5,
                "{tag}: original Tm changed unexpectedly ({ox}, {oy})"
            );
            assert!(
                !extracted(&out).contains("DRAFT"),
                "{tag}: {}",
                extracted(&out)
            );
            let _ = std::fs::remove_file(&src);
            let _ = std::fs::remove_file(&out);
        }
    }

    fn paint_rects(path: &Path) -> Vec<[f64; 4]> {
        let bytes = all_page_content(path);
        let parsed = Content::decode_strict(&bytes).expect("decode output content");
        let mut rects = Vec::new();
        for op in &parsed.operations {
            if op.operator == "re" && op.operands.len() >= 4 {
                rects.push([
                    num(&op.operands[0]),
                    num(&op.operands[1]),
                    num(&op.operands[2]),
                    num(&op.operands[3]),
                ]);
            }
        }
        rects
    }

    #[test]
    fn n3_rect_and_text_origin_use_real_helvetica_widths() {
        // N3: the painted rect and the drawn FINAL must sit at the
        // REAL Helvetica advance positions, not the core 0.55em
        // estimate. Hand-computed (1000ths em, origin x=72):
        //  - "Status: " (14pt) = 3391 -> x=119.474; DRAFT = 3333 ->
        //    width 46.662 (estimate would paint 133.6..172.1).
        //  - "Please find the attached invoice " (12pt) = 14397 ->
        //    x=244.764; DRAFT width 39.996 (estimate: 289.8..322.8).
        let cases: [(&str, i64, f64, f64); 2] = [
            ("Status: DRAFT version 2", 14, 119.474, 46.662),
            (
                "Please find the attached invoice DRAFT for final review",
                12,
                244.764,
                39.996,
            ),
        ];
        for (line, size, exp_x, exp_w) in cases {
            let content = format!("BT /F1 {size} Tf 1 0 0 1 72 652 Tm ({line}) Tj ET\n");
            let src = write_pdf("n3-src", &build_custom_pdf(content.as_bytes(), None, false));
            assert!(extracted(&src).contains("DRAFT"), "fixture: {line}");
            let out = temp_path("n3-out");
            let report =
                replace_text(&src, &out, &[rule("DRAFT", "FINAL")], None).expect("replace");
            assert_eq!(report.replaced.len(), 1, "{line}: {report:?}");
            assert!(report.skipped.is_empty(), "{line}: {report:?}");
            let rects = paint_rects(&out);
            assert_eq!(rects.len(), 1, "{line}: paint rects {rects:?}");
            let [rx, ry, rw, rh] = rects[0];
            assert!(
                (rx - exp_x).abs() < 0.6 && (rw - exp_w).abs() < 0.6,
                "{line}: rect x/w must be real-width ({exp_x}, {exp_w}), got ({rx}, {rw})"
            );
            assert!(
                (ry - 652.0).abs() < 0.6 && (rh - size as f64).abs() < 0.6,
                "{line}: rect y/h must be (652, {size}), got ({ry}, {rh})"
            );
            let (tx, ty) = tm_before_text(&out, b"FINAL");
            assert!(
                (tx - exp_x).abs() < 0.6 && (ty - 652.0).abs() < 0.6,
                "{line}: FINAL Tm must be ({exp_x}, 652), got ({tx}, {ty})"
            );
            let text = extracted(&out);
            assert!(text.contains("FINAL"), "{line}: {text}");
            assert!(!text.contains("DRAFT"), "{line}: {text}");
            let _ = std::fs::remove_file(&src);
            let _ = std::fs::remove_file(&out);
        }
    }

    fn build_pdf_with_font(content: &[u8], base_font: &[u8], widths: Option<Vec<i64>>) -> Vec<u8> {
        let mut doc = lopdf::Document::with_version("1.7");
        let mut font = lopdf::Dictionary::new();
        font.set("Type", Object::Name(b"Font".to_vec()));
        font.set("Subtype", Object::Name(b"Type1".to_vec()));
        font.set("BaseFont", Object::Name(base_font.to_vec()));
        if let Some(w) = widths {
            font.set("FirstChar", Object::Integer(32));
            font.set("LastChar", Object::Integer(32 + w.len() as i64 - 1));
            font.set(
                "Widths",
                Object::Array(w.iter().map(|v| Object::Integer(*v)).collect()),
            );
        }
        let font_id = doc.add_object(Object::Dictionary(font));
        let mut font_map = lopdf::Dictionary::new();
        font_map.set("F1", Object::Reference(font_id));
        let mut resources = lopdf::Dictionary::new();
        resources.set("Font", Object::Dictionary(font_map));
        let content_id = doc.add_object(Object::Stream(lopdf::Stream::new(
            lopdf::Dictionary::new(),
            content.to_vec(),
        )));
        let mut pages_node = lopdf::Dictionary::new();
        pages_node.set("Type", Object::Name(b"Pages".to_vec()));
        pages_node.set("Count", Object::Integer(1));
        let pages_id = doc.add_object(Object::Dictionary(pages_node));
        let mut page = lopdf::Dictionary::new();
        page.set("Type", Object::Name(b"Page".to_vec()));
        page.set("Parent", Object::Reference(pages_id));
        page.set("Contents", Object::Reference(content_id));
        page.set("Resources", Object::Dictionary(resources));
        page.set(
            "MediaBox",
            Object::Array(vec![
                Object::Integer(0),
                Object::Integer(0),
                Object::Integer(612),
                Object::Integer(792),
            ]),
        );
        let page_id = doc.add_object(Object::Dictionary(page));
        if let Ok(Object::Dictionary(node)) = doc.get_object_mut(pages_id) {
            node.set("Kids", Object::Array(vec![Object::Reference(page_id)]));
        }
        let mut catalog = lopdf::Dictionary::new();
        catalog.set("Type", Object::Name(b"Catalog".to_vec()));
        catalog.set("Pages", Object::Reference(pages_id));
        let catalog_id = doc.add_object(Object::Dictionary(catalog));
        doc.trailer.set("Root", Object::Reference(catalog_id));
        let mut buf = Vec::new();
        doc.save_to(&mut buf).expect("build font-variant pdf");
        buf
    }

    #[test]
    fn n3_custom_font_widths_drive_rect_and_origin() {
        // N3 /Widths + Courier family: every glyph 300 thousandths
        // here, so at 14pt "Status: " = 8*300*14/1000 = 33.6 ->
        // x=105.6 and DRAFT width = 21.0. A Helvetica-only width
        // table (or the 0.55 estimate) puts both elsewhere.
        let content = b"BT /F1 14 Tf 1 0 0 1 72 652 Tm (Status: DRAFT version 2) Tj ET\n";
        let widths: Vec<i64> = (32..=126).map(|_| 300).collect();
        let src = write_pdf(
            "n3w-src",
            &build_pdf_with_font(content, b"Helvetica", Some(widths)),
        );
        assert!(extracted(&src).contains("DRAFT"));
        let out = temp_path("n3w-out");
        let report = replace_text(&src, &out, &[rule("DRAFT", "FINAL")], None).expect("replace");
        assert_eq!(report.replaced.len(), 1, "{report:?}");
        let rects = paint_rects(&out);
        assert_eq!(rects.len(), 1, "rects {rects:?}");
        assert!(
            (rects[0][0] - 105.6).abs() < 0.6 && (rects[0][2] - 21.0).abs() < 0.6,
            "rect must use the font /Widths (105.6, 21.0), got {:?}",
            rects[0]
        );
        let (tx, ty) = tm_before_text(&out, b"FINAL");
        assert!(
            (tx - 105.6).abs() < 0.6 && (ty - 652.0).abs() < 0.6,
            "FINAL Tm must use /Widths origin (105.6, 652), got ({tx}, {ty})"
        );
        // Round-2 regression pin: the auto-fit size must be computed
        // from the SAME /Widths rect (21.0pt), not the family table
        // (45.9pt). Pre-fix the fitted size stayed 14 and FINAL
        // (HELVETICA-drawn, 2834 thousandths) ended at
        // 105.6 + 39.68 = 145.28, i.e. 18.68pt past the rect end
        // 126.6, over the following text. Correct fit:
        // 21.0 * 1000 / 2834 = 7.41pt, painted end == rect end.
        let painted_end = tx + text_width("FINAL", report.replaced[0].font_size);
        let rect_end = rects[0][0] + rects[0][2];
        assert!(
            painted_end <= rect_end + 0.5,
            "FINAL must end within its rect (pre-fix 145.28 vs 126.6): painted_end {painted_end} > rect_end {rect_end} at font_size {}",
            report.replaced[0].font_size
        );
        assert!(
            (report.replaced[0].font_size - 7.41).abs() < 0.6,
            "auto-fit must shrink to the /Widths rect (~7.41pt), got {}",
            report.replaced[0].font_size
        );
        assert!(
            extracted(&out).contains("FINAL"),
            "shrunk FINAL must actually be painted: {}",
            extracted(&out)
        );

        // Explicit-size path on the same fixture: 14pt FINAL needs
        // 39.68pt but the real rect is 21.0pt, so it must be
        // reported overflowed and left untouched (pre-fix the
        // family-table width 45.9pt let it paint past the rect).
        let out2 = temp_path("n3w-explicit-out");
        let options = ReplaceTextOptions {
            font_size: Some(14.0),
            ..ReplaceTextOptions::default()
        };
        let report2 =
            replace_text_with_options(&src, &out2, &[rule("DRAFT", "FINAL")], None, &options)
                .expect("explicit replace");
        assert!(report2.replaced.is_empty(), "{report2:?}");
        assert_eq!(report2.overflowed.len(), 1, "{report2:?}");
        assert_eq!(report2.overflowed[0].font_size, 14.0, "{report2:?}");
        assert!(
            (report2.overflowed[0].bbox[2] - report2.overflowed[0].bbox[0] - 21.0).abs() < 0.6,
            "overflow bbox must be the real /Widths extent (21.0), got {:?}",
            report2.overflowed[0].bbox
        );
        let text2 = extracted(&out2);
        assert!(text2.contains("DRAFT"), "original must remain: {text2}");
        assert!(!text2.contains("FINAL"), "{text2}");
        let _ = std::fs::remove_file(&out2);
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn n3_courier_family_and_tc_use_real_advances() {
        // Courier (no /Widths): every glyph 600 thousandths, so at
        // 14pt "Status: " = 67.2 -> x=139.2, DRAFT width 42.0.
        let content = b"BT /F1 14 Tf 1 0 0 1 72 652 Tm (Status: DRAFT version 2) Tj ET\n";
        let src = write_pdf(
            "n3courier-src",
            &build_pdf_with_font(content, b"Courier", None),
        );
        assert!(extracted(&src).contains("DRAFT"));
        let out = temp_path("n3courier-out");
        let report = replace_text(&src, &out, &[rule("DRAFT", "FINAL")], None).expect("replace");
        assert_eq!(report.replaced.len(), 1, "{report:?}");
        let rects = paint_rects(&out);
        assert_eq!(rects.len(), 1, "rects {rects:?}");
        assert!(
            (rects[0][0] - 139.2).abs() < 0.6 && (rects[0][2] - 42.0).abs() < 0.6,
            "Courier rect must be (139.2, 42.0), got {:?}",
            rects[0]
        );

        // Tc=2 on Helvetica: prefix advance gains 2pt per glyph ->
        // x = 72 + 47.474 + 16 = 135.474; DRAFT width gains 10 ->
        // 56.662, and the TJ adjustment must carry the same Tc on
        // the removed glyphs: -(3333 + 10/14*1000) = -4047.
        let content_tc = b"BT /F1 14 Tf 2 Tc 1 0 0 1 72 652 Tm (Status: DRAFT version 2) Tj ET\n";
        let src = write_pdf("n3tc-src", &build_custom_pdf(content_tc, None, false));
        assert!(extracted(&src).contains("DRAFT"));
        let out = temp_path("n3tc-out");
        let report = replace_text(&src, &out, &[rule("DRAFT", "FINAL")], None).expect("replace");
        assert_eq!(report.replaced.len(), 1, "{report:?}");
        let rects = paint_rects(&out);
        assert_eq!(rects.len(), 1, "rects {rects:?}");
        assert!(
            (rects[0][0] - 135.474).abs() < 0.6 && (rects[0][2] - 56.662).abs() < 0.6,
            "Tc rect must be (135.474, 56.662), got {:?}",
            rects[0]
        );
        let (tx, _ty) = tm_before_text(&out, b"FINAL");
        assert!(
            (tx - 135.474).abs() < 0.6,
            "FINAL Tm x must include Tc prefix, got {tx}"
        );
        let bytes = all_page_content(&out);
        let parsed = Content::decode_strict(&bytes).expect("decode output content");
        let mut adj_found = false;
        for op in &parsed.operations {
            if op.operator == "TJ" && shown_bytes(op).windows(7).any(|w| w == b"version") {
                if let Some(Object::Array(parts)) = op.operands.first() {
                    adj_found = parts.iter().any(|p| matches!(p, Object::Integer(-4047)));
                }
            }
        }
        assert!(adj_found, "TJ adjustment must include Tc (-4047)");
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn n4_form_match_is_refused_page_match_is_replaced() {
        // N4: a Form XObject drawn first shows (DRAFT) at baseline
        // 640; the page content shows (DRAFT) at 654.4, same x, 12pt.
        // Core extracts both. The form candidate must NOT claim the
        // page operator: the page text is replaced (FINAL at the
        // page baseline), the form text is reported skipped and
        // stays extractable exactly once.
        let mut doc = lopdf::Document::with_version("1.7");
        let mut font = lopdf::Dictionary::new();
        font.set("Type", Object::Name(b"Font".to_vec()));
        font.set("Subtype", Object::Name(b"Type1".to_vec()));
        font.set("BaseFont", Object::Name(b"Helvetica".to_vec()));
        let font_id = doc.add_object(Object::Dictionary(font));
        let mut form_font_map = lopdf::Dictionary::new();
        form_font_map.set("F1", Object::Reference(font_id));
        let mut form_resources = lopdf::Dictionary::new();
        form_resources.set("Font", Object::Dictionary(form_font_map));
        let mut form_dict = lopdf::Dictionary::new();
        form_dict.set("Type", Object::Name(b"XObject".to_vec()));
        form_dict.set("Subtype", Object::Name(b"Form".to_vec()));
        form_dict.set(
            "BBox",
            Object::Array(vec![
                Object::Integer(0),
                Object::Integer(0),
                Object::Integer(612),
                Object::Integer(792),
            ]),
        );
        form_dict.set("Resources", Object::Dictionary(form_resources));
        let form_id = doc.add_object(Object::Stream(lopdf::Stream::new(
            form_dict,
            b"BT /F1 12 Tf 1 0 0 1 72 640 Tm (DRAFT) Tj ET\n".to_vec(),
        )));
        let mut font_map = lopdf::Dictionary::new();
        font_map.set("F1", Object::Reference(font_id));
        let mut xobject_map = lopdf::Dictionary::new();
        xobject_map.set("Fm1", Object::Reference(form_id));
        let mut resources = lopdf::Dictionary::new();
        resources.set("Font", Object::Dictionary(font_map));
        resources.set("XObject", Object::Dictionary(xobject_map));
        let content_id = doc.add_object(Object::Stream(lopdf::Stream::new(
            lopdf::Dictionary::new(),
            b"q /Fm1 Do Q\nBT /F1 12 Tf 1 0 0 1 72 654.4 Tm (DRAFT) Tj ET\n".to_vec(),
        )));
        let mut pages_node = lopdf::Dictionary::new();
        pages_node.set("Type", Object::Name(b"Pages".to_vec()));
        pages_node.set("Count", Object::Integer(1));
        let pages_id = doc.add_object(Object::Dictionary(pages_node));
        let mut page = lopdf::Dictionary::new();
        page.set("Type", Object::Name(b"Page".to_vec()));
        page.set("Parent", Object::Reference(pages_id));
        page.set("Contents", Object::Reference(content_id));
        page.set("Resources", Object::Dictionary(resources));
        page.set(
            "MediaBox",
            Object::Array(vec![
                Object::Integer(0),
                Object::Integer(0),
                Object::Integer(612),
                Object::Integer(792),
            ]),
        );
        let page_id = doc.add_object(Object::Dictionary(page));
        if let Ok(Object::Dictionary(node)) = doc.get_object_mut(pages_id) {
            node.set("Kids", Object::Array(vec![Object::Reference(page_id)]));
        }
        let mut catalog = lopdf::Dictionary::new();
        catalog.set("Type", Object::Name(b"Catalog".to_vec()));
        catalog.set("Pages", Object::Reference(pages_id));
        let catalog_id = doc.add_object(Object::Dictionary(catalog));
        doc.trailer.set("Root", Object::Reference(catalog_id));
        let mut buf = Vec::new();
        doc.save_to(&mut buf).expect("build form fixture");
        let src = write_pdf("n4-src", &buf);
        let before = span_texts(&src);
        assert_eq!(before.len(), 2, "fixture spans: {before:?}");
        assert!(before.iter().all(|s| s.contains("DRAFT")), "{before:?}");

        let out = temp_path("n4-out");
        let report = replace_text(&src, &out, &[rule("DRAFT", "FINAL")], None).expect("replace");
        assert_eq!(report.replaced.len(), 1, "only the page DRAFT: {report:?}");
        // Page baseline 654.4 in a 792-high box -> tl y1 = 137.6.
        assert!(
            (report.replaced[0].bbox[3] - 137.6).abs() < 1.0,
            "replaced bbox must be the page line (tl y1 137.6), got {:?}",
            report.replaced[0].bbox
        );
        assert_eq!(report.skipped.len(), 1, "{report:?}");
        assert!(
            report.skipped[0].reason.contains("Form XObject"),
            "form match must be refused as form-resident, got: {}",
            report.skipped[0].reason
        );
        let (tx, ty) = tm_before_text(&out, b"FINAL");
        assert!(
            (tx - 72.0).abs() < 0.6 && (ty - 654.4).abs() < 0.6,
            "FINAL must be drawn at the page baseline (72, 654.4), got ({tx}, {ty})"
        );
        let text = extracted(&out);
        assert!(text.contains("FINAL"), "{text}");
        assert_eq!(
            text.matches("DRAFT").count(),
            1,
            "only the form DRAFT may remain extractable: {text}"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn scaled_text_matrix_run_is_replaced_not_skipped() {
        // D22: font size baked into Tm (`12 0 0 12 ...`, Tf 1) is
        // positive axis-aligned scaling, not rotation.
        let content = b"BT /F1 1 Tf 12 0 0 12 72 652 Tm (DRAFT) Tj ET\n".to_vec();
        let src = write_pdf("d22-src", &build_custom_pdf(&content, None, false));
        assert!(
            extracted(&src).contains("DRAFT"),
            "fixture must extract DRAFT: {}",
            extracted(&src)
        );
        let out = temp_path("d22-out");
        let report = replace_text(&src, &out, &[rule("DRAFT", "FINAL")], None).expect("replace");
        assert_eq!(report.replaced.len(), 1, "{report:?}");
        assert!(report.skipped.is_empty(), "{report:?}");
        let text = extracted(&out);
        assert!(text.contains("FINAL"), "{text}");
        assert!(!text.contains("DRAFT"), "{text}");
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn undecodable_form_attempts_consume_expansion_budget() {
        // Round-2 minor: the form-expansion budget must be spent on
        // ATTEMPT, before decode. Repeated `Do` at a form that
        // cannot be decoded previously never decremented it, so a
        // hostile page could spin the scan unboundedly (and a later
        // decodable form still got scanned after 250 bad attempts).
        let mut doc = lopdf::Document::with_version("1.7");
        let mut bad_dict = lopdf::Dictionary::new();
        bad_dict.set("Type", Object::Name(b"XObject".to_vec()));
        bad_dict.set("Subtype", Object::Name(b"Form".to_vec()));
        // Unclosed literal string: `Content::decode_strict` rejects
        // this (lopdf's own parser_aux corrupted-data case), so the
        // form is undecodable even though decompression is trivial.
        let bad_id = doc.add_object(Object::Stream(lopdf::Stream::new(
            bad_dict,
            b"q 1 0 0 1 10 10 cm (corrupted Q".to_vec(),
        )));
        let undecodable = match doc.get_object(bad_id) {
            Ok(Object::Stream(stream)) => stream
                .decompressed_content()
                .map(|bytes| Content::decode_strict(&bytes).is_err())
                .unwrap_or(true),
            _ => panic!("bad form fixture missing"),
        };
        assert!(undecodable, "fixture form must actually be undecodable");

        let mut good_dict = lopdf::Dictionary::new();
        good_dict.set("Type", Object::Name(b"XObject".to_vec()));
        good_dict.set("Subtype", Object::Name(b"Form".to_vec()));
        good_dict.set(
            "BBox",
            Object::Array(vec![
                Object::Integer(0),
                Object::Integer(0),
                Object::Integer(612),
                Object::Integer(792),
            ]),
        );
        let good_id = doc.add_object(Object::Stream(lopdf::Stream::new(
            good_dict,
            b"BT /F1 12 Tf 1 0 0 1 72 700 Tm (GOOD) Tj ET\n".to_vec(),
        )));

        let mut xobjects = lopdf::Dictionary::new();
        xobjects.set("Bad", Object::Reference(bad_id));
        xobjects.set("Good", Object::Reference(good_id));
        let mut resources = lopdf::Dictionary::new();
        resources.set("XObject", Object::Dictionary(xobjects));
        let resources = Object::Dictionary(resources);

        let do_op = |name: &[u8]| Operation {
            operator: "Do".to_string(),
            operands: vec![Object::Name(name.to_vec())],
        };

        // Control: the decodable form IS scanned with budget to
        // spare (the test is not vacuous — scanning itself works).
        let contents = vec![Content {
            operations: vec![do_op(b"Good")],
        }];
        let mut budget = MAX_FORM_EXPANSIONS;
        let mut out = Vec::new();
        scan_shown_text(&doc, &contents, Some(&resources), &mut out, &mut budget)
            .expect("scan shown text");
        assert_eq!(out.len(), 1, "good form must be scanned");
        assert!(
            out[0].bytes.windows(4).any(|w| w == b"GOOD"),
            "good form text must be recorded"
        );
        assert_eq!(budget, MAX_FORM_EXPANSIONS - 1);

        // Hostile: 250 undecodable attempts, then the good form.
        // Pre-fix the budget stayed at MAX (only successful decodes
        // decremented) and the good form was still scanned.
        let mut ops: Vec<Operation> = (0..250).map(|_| do_op(b"Bad")).collect();
        ops.push(do_op(b"Good"));
        let contents = vec![Content { operations: ops }];
        let mut budget = MAX_FORM_EXPANSIONS;
        let mut out = Vec::new();
        scan_shown_text(&doc, &contents, Some(&resources), &mut out, &mut budget)
            .expect("scan shown text");
        assert_eq!(
            budget, 0,
            "undecodable attempts must consume the expansion budget"
        );
        assert_eq!(
            out.len(),
            0,
            "good form after the budget is spent on bad attempts must not be scanned"
        );
    }

    /// TJ integer adjustments of the output op whose shown bytes
    /// contain `needle` (empty when no such op exists).
    fn tj_adjustments(path: &Path, needle: &[u8]) -> Vec<i64> {
        let bytes = all_page_content(path);
        let parsed = Content::decode_strict(&bytes).expect("decode output content");
        for op in &parsed.operations {
            if op.operator == "TJ" && shown_bytes(op).windows(needle.len()).any(|w| w == needle) {
                if let Some(Object::Array(parts)) = op.operands.first() {
                    return parts
                        .iter()
                        .filter_map(|p| match p {
                            Object::Integer(v) => Some(*v),
                            _ => None,
                        })
                        .collect();
                }
            }
        }
        Vec::new()
    }

    #[test]
    fn n9_indirect_contents_array_is_edited() {
        // N9: /Contents is an (indirect) array object whose id was
        // treated as a stream id, so every match on such a page was
        // skipped as "unsupported font encoding or layout". The
        // one-level indirect array must be flattened and edited
        // end-to-end; nested indirect arrays are pinned at the
        // `page_stream_ids` level below (core's extractor, which
        // locates spans, only resolves one level of indirection —
        // a core-crate limitation outside this fix).
        fn build_indirect_contents() -> Vec<u8> {
            let mut doc = lopdf::Document::with_version("1.7");
            let mut font = lopdf::Dictionary::new();
            font.set("Type", Object::Name(b"Font".to_vec()));
            font.set("Subtype", Object::Name(b"Type1".to_vec()));
            font.set("BaseFont", Object::Name(b"Helvetica".to_vec()));
            let font_id = doc.add_object(Object::Dictionary(font));
            let mut font_map = lopdf::Dictionary::new();
            font_map.set("F1", Object::Reference(font_id));
            let mut resources = lopdf::Dictionary::new();
            resources.set("Font", Object::Dictionary(font_map));
            let stream_a = doc.add_object(Object::Stream(lopdf::Stream::new(
                lopdf::Dictionary::new(),
                b"q 1 1 1 rg 0 0 10 10 re f Q\n".to_vec(),
            )));
            let stream_b = doc.add_object(Object::Stream(lopdf::Stream::new(
                lopdf::Dictionary::new(),
                b"BT /F1 14 Tf 1 0 0 1 72 652 Tm (Status: DRAFT version 2) Tj ET\n".to_vec(),
            )));
            let inner_array = doc.add_object(Object::Array(vec![
                Object::Reference(stream_a),
                Object::Reference(stream_b),
            ]));
            let contents_id = inner_array;
            let mut pages_node = lopdf::Dictionary::new();
            pages_node.set("Type", Object::Name(b"Pages".to_vec()));
            pages_node.set("Count", Object::Integer(1));
            let pages_id = doc.add_object(Object::Dictionary(pages_node));
            let mut page = lopdf::Dictionary::new();
            page.set("Type", Object::Name(b"Page".to_vec()));
            page.set("Parent", Object::Reference(pages_id));
            page.set("Contents", Object::Reference(contents_id));
            page.set("Resources", Object::Dictionary(resources));
            page.set(
                "MediaBox",
                Object::Array(vec![
                    Object::Integer(0),
                    Object::Integer(0),
                    Object::Integer(612),
                    Object::Integer(792),
                ]),
            );
            let page_id = doc.add_object(Object::Dictionary(page));
            if let Ok(Object::Dictionary(node)) = doc.get_object_mut(pages_id) {
                node.set("Kids", Object::Array(vec![Object::Reference(page_id)]));
            }
            let mut catalog = lopdf::Dictionary::new();
            catalog.set("Type", Object::Name(b"Catalog".to_vec()));
            catalog.set("Pages", Object::Reference(pages_id));
            let catalog_id = doc.add_object(Object::Dictionary(catalog));
            doc.trailer.set("Root", Object::Reference(catalog_id));
            let mut buf = Vec::new();
            doc.save_to(&mut buf).expect("build indirect-contents pdf");
            buf
        }

        {
            let src = write_pdf("n9flat-src", &build_indirect_contents());
            let before = std::fs::read(&src).expect("reread src");
            assert!(
                extracted(&src).contains("DRAFT"),
                "fixture must contain DRAFT: {}",
                extracted(&src)
            );
            let out = temp_path("n9flat-out");
            let report =
                replace_text(&src, &out, &[rule("DRAFT", "FINAL")], None).expect("replace");
            assert_eq!(
                report.replaced.len(),
                1,
                "indirect /Contents array must be edited, got {report:?}"
            );
            assert!(
                report.skipped.is_empty(),
                "no skip expected: {:?}",
                report.skipped
            );
            let text = extracted(&out);
            assert!(text.contains("FINAL"), "output: {text}");
            assert!(
                !text.contains("DRAFT"),
                "original must leave the text layer: {text}"
            );
            assert_eq!(
                std::fs::read(&src).expect("reread src after"),
                before,
                "input file must be unchanged"
            );
            let _ = std::fs::remove_file(&src);
            let _ = std::fs::remove_file(&out);
        }

        // Nested indirect arrays flatten at the stream-id level:
        // /Contents -> [ref -> [ref -> [stream_a, stream_b]]] must
        // yield exactly the two stream ids (pre-fix it yielded the
        // outer array id). End-to-end editing of this shape is
        // blocked upstream by core's span extractor, noted above.
        let mut doc = lopdf::Document::with_version("1.7");
        let stream_a = doc.add_object(Object::Stream(lopdf::Stream::new(
            lopdf::Dictionary::new(),
            b"q Q\n".to_vec(),
        )));
        let stream_b = doc.add_object(Object::Stream(lopdf::Stream::new(
            lopdf::Dictionary::new(),
            b"BT ET\n".to_vec(),
        )));
        let inner = doc.add_object(Object::Array(vec![
            Object::Reference(stream_a),
            Object::Reference(stream_b),
        ]));
        let outer = doc.add_object(Object::Array(vec![Object::Reference(inner)]));
        let mut page = lopdf::Dictionary::new();
        page.set("Contents", Object::Reference(outer));
        let page_id = doc.add_object(Object::Dictionary(page));
        let ids = page_stream_ids(&mut doc, page_id).expect("flatten nested contents");
        assert_eq!(
            ids,
            vec![stream_a, stream_b],
            "nested indirect /Contents arrays must flatten to the stream ids"
        );
    }

    #[test]
    fn n13_courier_custom_widths_and_tw_drive_tj_adjustment() {
        // N13: the TJ adjustment must equal the REMOVED text's real
        // advance: the span font's /Widths when present, else its
        // per-face base-14 AFM table, plus Tc/Tw on the removed
        // characters. Helvetica-only math inserts 3333 for Courier
        // "DRAFT" (real: 3000) and shifts following text.
        // Courier (no /Widths): 5 glyphs * 600 = 3000 at any size.
        let content = b"BT /F1 12 Tf 1 0 0 1 72 652 Tm (DRAFT version 2) Tj ET\n";
        let src = write_pdf(
            "n13courier-src",
            &build_pdf_with_font(content, b"Courier", None),
        );
        assert!(extracted(&src).contains("DRAFT"));
        let out = temp_path("n13courier-out");
        let report = replace_text(&src, &out, &[rule("DRAFT", "FINAL")], None).expect("replace");
        assert_eq!(report.replaced.len(), 1, "{report:?}");
        let adjs = tj_adjustments(&out, b"version");
        assert!(
            adjs.contains(&-3000),
            "Courier TJ adjustment must be -3000 (not Helvetica -3333), got {adjs:?}"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);

        // Custom /Widths (300 per glyph): removed thousandths = 1500.
        let widths: Vec<i64> = (32..=126).map(|_| 300).collect();
        let src = write_pdf(
            "n13widths-src",
            &build_pdf_with_font(content, b"Helvetica", Some(widths)),
        );
        assert!(extracted(&src).contains("DRAFT"));
        let out = temp_path("n13widths-out");
        let report = replace_text(&src, &out, &[rule("DRAFT", "FINAL")], None).expect("replace");
        assert_eq!(report.replaced.len(), 1, "{report:?}");
        let adjs = tj_adjustments(&out, b"version");
        assert!(
            adjs.contains(&-1500),
            "custom-/Widths TJ adjustment must be -1500, got {adjs:?}"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);

        // Tw on a removed space: Helvetica glyphs of "A DRAFT" are
        // 667+278+722+722+667+611+611 = 4278 thousandths; Tw=12pt at
        // 12pt font adds 12*1000/12 = 1000 -> adjustment -5278.
        let content_tw = b"BT /F1 12 Tf 12 Tw 1 0 0 1 72 652 Tm (A DRAFT B) Tj ET\n";
        let src = write_pdf("n13tw-src", &build_custom_pdf(content_tw, None, false));
        assert!(extracted(&src).contains("DRAFT"));
        let out = temp_path("n13tw-out");
        let report = replace_text(&src, &out, &[rule("A DRAFT", "X")], None).expect("replace");
        assert_eq!(report.replaced.len(), 1, "{report:?}");
        let adjs = tj_adjustments(&out, b"B");
        assert!(
            adjs.contains(&-5278),
            "Tw-inclusive TJ adjustment must be -5278, got {adjs:?}"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn n13_quote_operator_tc_is_applied_to_removed_text() {
        // N13 (residual): the `"` operator sets Tw/Tc from its own
        // operands BEFORE showing its string. The scan recorded the
        // stale (zero) spacing, so the paint rect and the TJ
        // adjustment ignored the Tc on the removed characters:
        // rect must be (135.474, 56.662) and adjustment -4047
        // (same numbers as the Tc-via-`Tc`-op case), not
        // (119.474, 46.662) / -3333.
        let content = b"BT /F1 14 Tf 14 TL 1 0 0 1 72 666 Tm 0 2 (Status: DRAFT version 2) \" ET\n";
        let src = write_pdf("n13quote-src", &build_custom_pdf(content, None, false));
        assert!(
            extracted(&src).contains("DRAFT"),
            "fixture must contain DRAFT: {}",
            extracted(&src)
        );
        let out = temp_path("n13quote-out");
        let report = replace_text(&src, &out, &[rule("DRAFT", "FINAL")], None).expect("replace");
        assert_eq!(report.replaced.len(), 1, "{report:?}");
        let rects = paint_rects(&out);
        assert_eq!(rects.len(), 1, "rects {rects:?}");
        assert!(
            (rects[0][0] - 135.474).abs() < 0.6 && (rects[0][2] - 56.662).abs() < 0.6,
            "rect must include the `\\\"` Tc (135.474, 56.662), got {:?}",
            rects[0]
        );
        let adjs = tj_adjustments(&out, b"version");
        assert!(
            adjs.contains(&-4047),
            "TJ adjustment must include the `\\\"` Tc (-4047), got {adjs:?}"
        );
        let text = extracted(&out);
        assert!(text.contains("FINAL"), "{text}");
        assert!(!text.contains("DRAFT"), "{text}");
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    // ---- 0.4.5 fix B (N3/N4/N5) -------------------------------------
    //
    // AFM reference widths (thousandths of an em) for character codes
    // 32..=126 under WinAnsiEncoding, transcribed from the URW
    // base-35 AFM CharMetrics shipped on the host under
    // /usr/share/fonts/type1/urw-base35/ — NOT by AFM `C` code: the
    // AFM `C` number is the glyph's StandardEncoding code, so the
    // width for a WinAnsi code is taken from the AFM row NAMED by
    // the WinAnsi glyph for that code (NimbusSans-Regular/-Bold/
    // -Italic/-BoldItalic for the Helvetica faces, NimbusRoman-*
    // for the Times faces, NimbusMonoPS-* for Courier). Standard
    // and WinAnsi agree on glyphs for codes 32..=126 except 39
    // (Standard `quoteright` vs WinAnsi `quotesingle`, AFM C169)
    // and 96 (Standard `quoteleft` vs WinAnsi `grave`, AFM C193);
    // those two entries per face below are the named-row values
    // (0.4.6 N11). These tables are embedded independently of the
    // production tables.

    const AFM_HELVETICA: [u32; 95] = [
        278, 278, 355, 556, 556, 889, 667, 191, 333, 333, 389, 584, 278, 333, 278, 278, 556, 556,
        556, 556, 556, 556, 556, 556, 556, 556, 278, 278, 584, 584, 584, 556, 1015, 667, 667, 722,
        722, 667, 611, 778, 722, 278, 500, 667, 556, 833, 722, 778, 667, 778, 722, 667, 611, 722,
        667, 944, 667, 667, 611, 278, 278, 278, 469, 556, 333, 556, 556, 500, 556, 556, 278, 556,
        556, 222, 222, 500, 222, 833, 556, 556, 556, 556, 333, 500, 278, 556, 500, 722, 500, 500,
        500, 334, 260, 334, 584,
    ];
    const AFM_HELVETICA_BOLD: [u32; 95] = [
        278, 333, 474, 556, 556, 889, 722, 238, 333, 333, 389, 584, 278, 333, 278, 278, 556, 556,
        556, 556, 556, 556, 556, 556, 556, 556, 333, 333, 584, 584, 584, 611, 975, 722, 722, 722,
        722, 667, 611, 778, 722, 278, 556, 722, 611, 833, 722, 778, 667, 778, 722, 667, 611, 722,
        667, 944, 667, 667, 611, 333, 278, 333, 584, 556, 333, 556, 611, 556, 611, 556, 333, 611,
        611, 278, 278, 556, 278, 889, 611, 611, 611, 611, 389, 556, 333, 611, 556, 778, 556, 556,
        500, 389, 280, 389, 584,
    ];
    // NimbusSans-BoldItalic (Helvetica-BoldOblique): printable
    // metrics identical to Helvetica-Bold in the AFM; kept as its
    // own pinned table so a future divergence is caught.
    const AFM_HELVETICA_BOLD_OBLIQUE: [u32; 95] = [
        278, 333, 474, 556, 556, 889, 722, 238, 333, 333, 389, 584, 278, 333, 278, 278, 556, 556,
        556, 556, 556, 556, 556, 556, 556, 556, 333, 333, 584, 584, 584, 611, 975, 722, 722, 722,
        722, 667, 611, 778, 722, 278, 556, 722, 611, 833, 722, 778, 667, 778, 722, 667, 611, 722,
        667, 944, 667, 667, 611, 333, 278, 333, 584, 556, 333, 556, 611, 556, 611, 556, 333, 611,
        611, 278, 278, 556, 278, 889, 611, 611, 611, 611, 389, 556, 333, 611, 556, 778, 556, 556,
        500, 389, 280, 389, 584,
    ];
    const AFM_HELVETICA_OBLIQUE: [u32; 95] = [
        278, 278, 355, 556, 556, 889, 667, 191, 333, 333, 389, 584, 278, 333, 278, 278, 556, 556,
        556, 556, 556, 556, 556, 556, 556, 556, 278, 278, 584, 584, 584, 556, 1015, 667, 667, 722,
        722, 667, 611, 778, 722, 278, 500, 667, 556, 833, 722, 778, 667, 778, 722, 667, 611, 722,
        667, 944, 667, 667, 611, 278, 278, 278, 469, 556, 333, 556, 556, 500, 556, 556, 278, 556,
        556, 222, 222, 500, 222, 833, 556, 556, 556, 556, 333, 500, 278, 556, 500, 722, 500, 500,
        500, 334, 260, 334, 584,
    ];
    const AFM_TIMES: [u32; 95] = [
        250, 333, 408, 500, 500, 833, 778, 180, 333, 333, 500, 564, 250, 333, 250, 278, 500, 500,
        500, 500, 500, 500, 500, 500, 500, 500, 278, 278, 564, 564, 564, 444, 921, 722, 667, 667,
        722, 611, 556, 722, 722, 333, 389, 722, 611, 889, 722, 722, 556, 722, 667, 556, 611, 722,
        722, 944, 722, 722, 611, 333, 278, 333, 469, 500, 333, 444, 500, 444, 500, 444, 333, 500,
        500, 278, 278, 500, 278, 778, 500, 500, 500, 500, 333, 389, 278, 500, 500, 722, 500, 500,
        444, 480, 200, 480, 541,
    ];
    const AFM_TIMES_BOLD: [u32; 95] = [
        250, 333, 555, 500, 500, 1000, 833, 278, 333, 333, 500, 570, 250, 333, 250, 278, 500, 500,
        500, 500, 500, 500, 500, 500, 500, 500, 333, 333, 570, 570, 570, 500, 930, 722, 667, 722,
        722, 667, 611, 778, 778, 389, 500, 778, 667, 944, 722, 778, 611, 778, 722, 556, 667, 722,
        722, 1000, 722, 722, 667, 333, 278, 333, 581, 500, 333, 500, 556, 444, 556, 444, 333, 500,
        556, 278, 333, 556, 278, 833, 556, 500, 556, 556, 444, 389, 333, 556, 500, 722, 500, 500,
        444, 394, 220, 394, 520,
    ];
    const AFM_TIMES_ITALIC: [u32; 95] = [
        250, 333, 420, 500, 500, 833, 778, 214, 333, 333, 500, 675, 250, 333, 250, 278, 500, 500,
        500, 500, 500, 500, 500, 500, 500, 500, 333, 333, 675, 675, 675, 500, 920, 611, 611, 667,
        722, 611, 611, 722, 722, 333, 444, 667, 556, 833, 667, 722, 611, 722, 611, 500, 556, 722,
        611, 833, 611, 556, 556, 389, 278, 389, 422, 500, 333, 500, 500, 444, 500, 444, 278, 500,
        500, 278, 278, 444, 278, 722, 500, 500, 500, 500, 389, 389, 278, 500, 444, 667, 444, 444,
        389, 400, 275, 400, 541,
    ];
    const AFM_TIMES_BOLD_ITALIC: [u32; 95] = [
        250, 389, 555, 500, 500, 833, 778, 278, 333, 333, 500, 570, 250, 333, 250, 278, 500, 500,
        500, 500, 500, 500, 500, 500, 500, 500, 333, 333, 570, 570, 570, 500, 832, 667, 667, 667,
        722, 667, 667, 722, 778, 389, 500, 667, 611, 889, 722, 722, 611, 722, 667, 556, 611, 722,
        667, 889, 667, 611, 611, 333, 278, 333, 570, 500, 333, 500, 500, 444, 500, 444, 333, 500,
        556, 278, 278, 500, 278, 778, 556, 500, 500, 500, 389, 389, 278, 556, 444, 667, 500, 444,
        389, 348, 220, 348, 570,
    ];

    #[test]
    fn afm_printable_ascii_widths_match_urw_base35_per_face() {
        // N3/N11: every base-14 face reachable without /Widths must
        // use its own AFM table keyed by the face's BUILT-IN
        // encoding (StandardEncoding when /Encoding is absent —
        // codes 39/96 pinned separately below; explicit WinAnsi is
        // pinned by `n11_winansi_high_range_…`). Pre-fix the tables
        // were keyed by AFM Standard code for WinAnsi-drawn text,
        // so WinAnsi `'`/` read 222 in Helvetica instead of
        // 191/333. Hyphen is 333 in Helvetica faces.
        let cases: [(&str, &[u32; 95]); 8] = [
            ("Helvetica", &AFM_HELVETICA),
            ("Helvetica-Bold", &AFM_HELVETICA_BOLD),
            ("Helvetica-BoldOblique", &AFM_HELVETICA_BOLD_OBLIQUE),
            ("Helvetica-Oblique", &AFM_HELVETICA_OBLIQUE),
            ("Times-Roman", &AFM_TIMES),
            ("Times-Bold", &AFM_TIMES_BOLD),
            ("Times-Italic", &AFM_TIMES_ITALIC),
            ("Times-BoldItalic", &AFM_TIMES_BOLD_ITALIC),
        ];
        // A font dict with NO /Encoding uses the face's built-in
        // encoding (= StandardEncoding for the text faces), NOT
        // WinAnsi: codes 39/96 are Standard `quoteright` /
        // `quoteleft`, whose AFM widths differ from WinAnsi
        // `quotesingle`/`grave` at the same codes. Every other
        // printable code agrees between the two encodings. The
        // Standard values below are the AFM rows NAMED
        // quoteright (C39) / quoteleft (C96) per face.
        let standard_quote_widths: [(&str, f64); 8] = [
            ("Helvetica", 222.0),
            ("Helvetica-Bold", 278.0),
            ("Helvetica-BoldOblique", 278.0),
            ("Helvetica-Oblique", 222.0),
            ("Times-Roman", 333.0),
            ("Times-Bold", 333.0),
            ("Times-Italic", 333.0),
            ("Times-BoldItalic", 333.0),
        ];
        for (face, expected) in cases {
            let doc = lopdf::Document::with_version("1.7");
            let mut dict = lopdf::Dictionary::new();
            dict.set("Subtype", Object::Name(b"Type1".to_vec()));
            dict.set("BaseFont", Object::Name(face.as_bytes().to_vec()));
            let widths = font_widths_for_dict(&doc, &dict);
            let quote = standard_quote_widths
                .iter()
                .find(|(f, _)| *f == face)
                .map(|(_, w)| *w)
                .expect("standard quote width for face");
            for code in 32u8..=126 {
                let want = if code == 39 || code == 96 {
                    quote
                } else {
                    f64::from(expected[usize::from(code - 32)])
                };
                assert_eq!(
                    widths[usize::from(code)],
                    want,
                    "{face} width of {:?} (code {code})",
                    code as char
                );
            }
        }
        // Courier family: the whole AFM is 600 for printable ASCII.
        for face in [
            "Courier",
            "Courier-Bold",
            "Courier-Oblique",
            "Courier-BoldOblique",
        ] {
            let doc = lopdf::Document::with_version("1.7");
            let mut dict = lopdf::Dictionary::new();
            dict.set("Subtype", Object::Name(b"Type1".to_vec()));
            dict.set("BaseFont", Object::Name(face.as_bytes().to_vec()));
            let widths = font_widths_for_dict(&doc, &dict);
            for code in 32u8..=126 {
                assert_eq!(
                    widths[usize::from(code)],
                    600.0,
                    "{face} width of {:?} must be 600",
                    code as char
                );
            }
        }
    }

    #[test]
    fn n3_review_example_prefixes_paint_at_real_afm_positions() {
        // N3 review examples (origin x=72, hand-derived from the
        // AFM tables above): pre-fix painted rects were
        // 214.8/369.4/329.5 (hyphen fallback, wrong Times widths,
        // regular table for Helvetica-Bold).
        type ExampleCase = (&'static str, &'static [u8], i64, &'static str, f64, f64);
        let cases: [ExampleCase; 3] = [
            (
                "helv-hyphen",
                b"Helvetica",
                12,
                "Date: 2026-12-30 Status: DRAFT rest",
                209.412,
                39.996,
            ),
            (
                "times",
                b"Times-Roman",
                12,
                "Please find the attached invoice and supporting documents DRAFT here",
                356.628,
                39.336,
            ),
            (
                "helv-bold",
                b"Helvetica-Bold",
                14,
                "Quarterly Business Review and Planning DRAFT here",
                348.206,
                47.432,
            ),
        ];
        for (tag, base_font, size, line, exp_x, exp_w) in cases {
            let content = format!("BT /F1 {size} Tf 1 0 0 1 72 652 Tm ({line}) Tj ET\n");
            let src = write_pdf(
                &format!("n3ex-{tag}-src"),
                &build_pdf_with_font(content.as_bytes(), base_font, None),
            );
            assert!(extracted(&src).contains("DRAFT"), "{tag} fixture");
            let out = temp_path(&format!("n3ex-{tag}-out"));
            let report =
                replace_text(&src, &out, &[rule("DRAFT", "FINAL")], None).expect("replace");
            assert_eq!(report.replaced.len(), 1, "{tag}: {report:?}");
            let rects = paint_rects(&out);
            assert_eq!(rects.len(), 1, "{tag}: rects {rects:?}");
            assert!(
                (rects[0][0] - exp_x).abs() < 0.6 && (rects[0][2] - exp_w).abs() < 0.6,
                "{tag}: rect must be ({exp_x}, {exp_w}), got {:?}",
                rects[0]
            );
            let (tx, ty) = tm_before_text(&out, b"FINAL");
            assert!(
                (tx - exp_x).abs() < 0.6 && (ty - 652.0).abs() < 0.6,
                "{tag}: FINAL Tm must be ({exp_x}, 652), got ({tx}, {ty})"
            );
            let _ = std::fs::remove_file(&src);
            let _ = std::fs::remove_file(&out);
        }
    }

    #[test]
    fn n4_q_restore_stops_tc_tw_leaking_into_later_text() {
        // N4 leak repro: Tc/Tw set inside `q ... Q` must be
        // restored by Q. Correct rect (119.474, 46.662) and TJ
        // adjustment -3333; the leaked-spacing values are
        // 135.5/192.1 and -4047.
        let content = b"q BT /F1 14 Tf 2 Tc 3 Tw 1 0 0 1 72 666 Tm (Other line here) Tj ET Q\nBT /F1 14 Tf 1 0 0 1 72 652 Tm (Status: DRAFT version 2) Tj ET\n".to_vec();
        let src = write_pdf("n4leak-src", &build_custom_pdf(&content, None, false));
        assert!(extracted(&src).contains("DRAFT"), "fixture");
        let out = temp_path("n4leak-out");
        let report = replace_text(&src, &out, &[rule("DRAFT", "FINAL")], None).expect("replace");
        assert_eq!(report.replaced.len(), 1, "{report:?}");
        let rects = paint_rects(&out);
        assert_eq!(rects.len(), 1, "rects {rects:?}");
        assert!(
            (rects[0][0] - 119.474).abs() < 0.6 && (rects[0][2] - 46.662).abs() < 0.6,
            "Q must restore Tc/Tw: rect (119.474, 46.662), got {:?}",
            rects[0]
        );
        let adjs = tj_adjustments(&out, b"version");
        assert!(
            adjs.contains(&-3333),
            "TJ adjustment must not carry leaked Tc (-3333), got {adjs:?}"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn n4_tz_horizontal_scaling_shrinks_real_gap_and_paint() {
        // N4 Tz repro: 80 Tz scales every advance by 0.8, so the
        // real gap is 110.0-147.3 (prefix 37.979, DRAFT 37.330 at
        // 14pt from x=72), not the unscaled 119.5-166.1.
        let content =
            b"BT /F1 14 Tf 80 Tz 1 0 0 1 72 652 Tm (Status: DRAFT version 2) Tj ET\n".to_vec();
        let src = write_pdf("n4tz-src", &build_custom_pdf(&content, None, false));
        assert!(extracted(&src).contains("DRAFT"), "fixture");
        let out = temp_path("n4tz-out");
        let report = replace_text(&src, &out, &[rule("DRAFT", "FINAL")], None).expect("replace");
        assert_eq!(report.replaced.len(), 1, "{report:?}");
        let rects = paint_rects(&out);
        assert_eq!(rects.len(), 1, "rects {rects:?}");
        assert!(
            (rects[0][0] - 109.979).abs() < 0.6 && (rects[0][2] - 37.330).abs() < 0.6,
            "80 Tz rect must be (109.979, 37.330), got {:?}",
            rects[0]
        );
        let (tx, ty) = tm_before_text(&out, b"FINAL");
        assert!(
            (tx - 109.979).abs() < 0.6 && (ty - 652.0).abs() < 0.6,
            "FINAL Tm must sit at the Tz-scaled origin (109.979, 652), got ({tx}, {ty})"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn n5_shared_content_stream_is_cloned_for_the_edited_page() {
        // N5: pages 1 and 2 share one content stream holding
        // (Status: DRAFT). Replacing on page 1 only must leave
        // page 2 untouched; replacing on both must report both.
        fn build_shared_stream_pdf() -> Vec<u8> {
            let mut doc = lopdf::Document::with_version("1.7");
            let mut font = lopdf::Dictionary::new();
            font.set("Type", Object::Name(b"Font".to_vec()));
            font.set("Subtype", Object::Name(b"Type1".to_vec()));
            font.set("BaseFont", Object::Name(b"Helvetica".to_vec()));
            let font_id = doc.add_object(Object::Dictionary(font));
            let mut font_map = lopdf::Dictionary::new();
            font_map.set("F1", Object::Reference(font_id));
            let mut resources = lopdf::Dictionary::new();
            resources.set("Font", Object::Dictionary(font_map));
            let content_id = doc.add_object(Object::Stream(lopdf::Stream::new(
                lopdf::Dictionary::new(),
                b"BT /F1 14 Tf 1 0 0 1 72 652 Tm (Status: DRAFT) Tj ET\n".to_vec(),
            )));
            let mut pages_node = lopdf::Dictionary::new();
            pages_node.set("Type", Object::Name(b"Pages".to_vec()));
            pages_node.set("Count", Object::Integer(2));
            let pages_id = doc.add_object(Object::Dictionary(pages_node));
            let mut kids = Vec::new();
            for _ in 0..2 {
                let mut page = lopdf::Dictionary::new();
                page.set("Type", Object::Name(b"Page".to_vec()));
                page.set("Parent", Object::Reference(pages_id));
                page.set("Contents", Object::Reference(content_id));
                page.set("Resources", Object::Dictionary(resources.clone()));
                page.set(
                    "MediaBox",
                    Object::Array(vec![
                        Object::Integer(0),
                        Object::Integer(0),
                        Object::Integer(612),
                        Object::Integer(792),
                    ]),
                );
                kids.push(Object::Reference(doc.add_object(Object::Dictionary(page))));
            }
            if let Ok(Object::Dictionary(node)) = doc.get_object_mut(pages_id) {
                node.set("Kids", Object::Array(kids));
            }
            let mut catalog = lopdf::Dictionary::new();
            catalog.set("Type", Object::Name(b"Catalog".to_vec()));
            catalog.set("Pages", Object::Reference(pages_id));
            let catalog_id = doc.add_object(Object::Dictionary(catalog));
            doc.trailer.set("Root", Object::Reference(catalog_id));
            let mut buf = Vec::new();
            doc.save_to(&mut buf).expect("build shared-stream pdf");
            buf
        }

        fn page_texts(path: &Path) -> Vec<String> {
            let bytes = std::fs::read(path).expect("read output");
            let pages = razorpdf_core::extractor::extract_document(&bytes, &path.to_string_lossy())
                .expect("extract output");
            pages
                .iter()
                .map(|p| {
                    p.spans
                        .iter()
                        .map(|s| s.text.as_str())
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .collect()
        }

        let src = write_pdf("n5-src", &build_shared_stream_pdf());
        let before = page_texts(&src);
        assert_eq!(before.len(), 2, "fixture pages: {before:?}");
        assert!(
            before.iter().all(|t| t.contains("DRAFT")),
            "both pages must start with DRAFT: {before:?}"
        );

        // Page 1 only: page 2 keeps DRAFT and gains no FINAL.
        let out = temp_path("n5-one-out");
        let report =
            replace_text(&src, &out, &[rule("DRAFT", "FINAL")], Some("1")).expect("replace p1");
        assert_eq!(report.replaced.len(), 1, "{report:?}");
        assert_eq!(report.replaced[0].page, 1, "{report:?}");
        let after = page_texts(&out);
        assert!(
            after[0].contains("FINAL") && !after[0].contains("DRAFT"),
            "page 1 replaced: {:?}",
            after[0]
        );
        assert!(
            after[1].contains("DRAFT") && !after[1].contains("FINAL"),
            "page 2 must keep DRAFT untouched: {:?}",
            after[1]
        );
        let _ = std::fs::remove_file(&out);

        // Both pages: both reported replaced, both carry FINAL.
        let out = temp_path("n5-both-out");
        let report =
            replace_text(&src, &out, &[rule("DRAFT", "FINAL")], None).expect("replace both");
        assert_eq!(report.replaced.len(), 2, "{report:?}");
        assert!(
            report.skipped.is_empty() && report.overflowed.is_empty(),
            "{report:?}"
        );
        let after = page_texts(&out);
        assert!(
            after
                .iter()
                .all(|t| t.contains("FINAL") && !t.contains("DRAFT")),
            "both pages replaced: {after:?}"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn n5_multi_stream_shared_contents_rewire_by_position() {
        // N5 round-2: pages 1 and 2 share Contents=[A, B], each
        // stream holding one DRAFT. Cloning the 2nd touched stream
        // must not reset the 1st slot to the original stream id
        // (stale-snapshot rewire left A's DRAFT extractable on the
        // edited page while reporting it replaced).
        fn build_multi_stream_shared_pdf() -> Vec<u8> {
            let mut doc = lopdf::Document::with_version("1.7");
            let mut font = lopdf::Dictionary::new();
            font.set("Type", Object::Name(b"Font".to_vec()));
            font.set("Subtype", Object::Name(b"Type1".to_vec()));
            font.set("BaseFont", Object::Name(b"Helvetica".to_vec()));
            let font_id = doc.add_object(Object::Dictionary(font));
            let mut font_map = lopdf::Dictionary::new();
            font_map.set("F1", Object::Reference(font_id));
            let mut resources = lopdf::Dictionary::new();
            resources.set("Font", Object::Dictionary(font_map));
            let stream_a = doc.add_object(Object::Stream(lopdf::Stream::new(
                lopdf::Dictionary::new(),
                b"BT /F1 14 Tf 1 0 0 1 72 652 Tm (Alpha DRAFT one) Tj ET\n".to_vec(),
            )));
            let stream_b = doc.add_object(Object::Stream(lopdf::Stream::new(
                lopdf::Dictionary::new(),
                b"BT /F1 14 Tf 1 0 0 1 72 620 Tm (Beta DRAFT two) Tj ET\n".to_vec(),
            )));
            let mut pages_node = lopdf::Dictionary::new();
            pages_node.set("Type", Object::Name(b"Pages".to_vec()));
            pages_node.set("Count", Object::Integer(2));
            let pages_id = doc.add_object(Object::Dictionary(pages_node));
            let mut kids = Vec::new();
            for _ in 0..2 {
                let mut page = lopdf::Dictionary::new();
                page.set("Type", Object::Name(b"Page".to_vec()));
                page.set("Parent", Object::Reference(pages_id));
                page.set(
                    "Contents",
                    Object::Array(vec![
                        Object::Reference(stream_a),
                        Object::Reference(stream_b),
                    ]),
                );
                page.set("Resources", Object::Dictionary(resources.clone()));
                page.set(
                    "MediaBox",
                    Object::Array(vec![
                        Object::Integer(0),
                        Object::Integer(0),
                        Object::Integer(612),
                        Object::Integer(792),
                    ]),
                );
                kids.push(Object::Reference(doc.add_object(Object::Dictionary(page))));
            }
            if let Ok(Object::Dictionary(node)) = doc.get_object_mut(pages_id) {
                node.set("Kids", Object::Array(kids));
            }
            let mut catalog = lopdf::Dictionary::new();
            catalog.set("Type", Object::Name(b"Catalog".to_vec()));
            catalog.set("Pages", Object::Reference(pages_id));
            let catalog_id = doc.add_object(Object::Dictionary(catalog));
            doc.trailer.set("Root", Object::Reference(catalog_id));
            let mut buf = Vec::new();
            doc.save_to(&mut buf).expect("build multi-stream pdf");
            buf
        }

        fn page_texts(path: &Path) -> Vec<String> {
            let bytes = std::fs::read(path).expect("read output");
            let pages = razorpdf_core::extractor::extract_document(&bytes, &path.to_string_lossy())
                .expect("extract output");
            pages
                .iter()
                .map(|p| {
                    p.spans
                        .iter()
                        .map(|s| s.text.as_str())
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .collect()
        }

        let src = write_pdf("n5-multi-src", &build_multi_stream_shared_pdf());
        let before = page_texts(&src);
        assert_eq!(before.len(), 2, "fixture pages: {before:?}");
        for text in &before {
            assert_eq!(
                text.matches("DRAFT").count(),
                2,
                "both pages must start with 2xDRAFT: {text:?}"
            );
            assert_eq!(text.matches("FINAL").count(), 0, "fixture: {text:?}");
        }

        // Page 1 only: page 1 loses both DRAFTs and gains both
        // FINALs; page 2 keeps both DRAFTs and gains no FINAL.
        let out = temp_path("n5-multi-one-out");
        let report =
            replace_text(&src, &out, &[rule("DRAFT", "FINAL")], Some("1")).expect("replace p1");
        assert_eq!(report.replaced.len(), 2, "{report:?}");
        assert!(
            report.replaced.iter().all(|r| r.page == 1),
            "page-1-only report: {report:?}"
        );
        let after = page_texts(&out);
        assert_eq!(after.len(), 2, "{after:?}");
        assert_eq!(
            after[0].matches("DRAFT").count(),
            0,
            "page 1 must have no DRAFT: {:?}",
            after[0]
        );
        assert_eq!(
            after[0].matches("FINAL").count(),
            2,
            "page 1 must have 2xFINAL: {:?}",
            after[0]
        );
        assert_eq!(
            after[1].matches("DRAFT").count(),
            2,
            "page 2 must keep 2xDRAFT: {:?}",
            after[1]
        );
        assert_eq!(
            after[1].matches("FINAL").count(),
            0,
            "page 2 must have no FINAL: {:?}",
            after[1]
        );
        let _ = std::fs::remove_file(&out);

        // Both pages: 2 replaced per page, no DRAFT anywhere.
        let out = temp_path("n5-multi-both-out");
        let report =
            replace_text(&src, &out, &[rule("DRAFT", "FINAL")], None).expect("replace both");
        assert_eq!(report.replaced.len(), 4, "{report:?}");
        assert_eq!(
            report.replaced.iter().filter(|r| r.page == 1).count(),
            2,
            "page 1 must report 2: {report:?}"
        );
        assert_eq!(
            report.replaced.iter().filter(|r| r.page == 2).count(),
            2,
            "page 2 must report 2: {report:?}"
        );
        assert!(
            report.skipped.is_empty() && report.overflowed.is_empty(),
            "{report:?}"
        );
        let after = page_texts(&out);
        assert_eq!(after.len(), 2, "{after:?}");
        for text in &after {
            assert_eq!(
                text.matches("DRAFT").count(),
                0,
                "no DRAFT anywhere: {text:?}"
            );
            assert_eq!(
                text.matches("FINAL").count(),
                2,
                "each page must have 2xFINAL: {text:?}"
            );
        }
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    // ---- 0.4.7 fix C (N11/N8 + same-page repeat + unselected page) --

    #[test]
    fn n11_winansi_high_range_widths_match_named_afm_glyphs() {
        // N11: WinAnsi codes 128..=255 must use the AFM width of the
        // glyph NAMED by WinAnsiEncoding for that code, per face —
        // not the flat 556/500 estimate. Constants transcribed from
        // the URW base-35 AFM rows by glyph name (e.g. Helvetica
        // `quoteright` 222, `emdash` 1000, `Euro` 556, `bullet`
        // 350; Times-Roman `quoteright` 333, `Euro` 500).
        // (code, Helvetica, Helvetica-Bold, Times-Roman, Times-Bold)
        let cases: [(u8, f64, f64, f64, f64); 13] = [
            (0x80, 556.0, 556.0, 500.0, 500.0),     // Euro
            (0x85, 1000.0, 1000.0, 1000.0, 1000.0), // ellipsis
            (0x91, 222.0, 278.0, 333.0, 333.0),     // quoteleft
            (0x92, 222.0, 278.0, 333.0, 333.0),     // quoteright
            (0x93, 333.0, 500.0, 444.0, 500.0),     // quotedblleft
            (0x94, 333.0, 500.0, 444.0, 500.0),     // quotedblright
            (0x95, 350.0, 350.0, 350.0, 350.0),     // bullet
            (0x96, 556.0, 556.0, 500.0, 500.0),     // endash
            (0x97, 1000.0, 1000.0, 1000.0, 1000.0), // emdash
            (0xA9, 737.0, 737.0, 760.0, 747.0),     // copyright
            (0xB7, 278.0, 278.0, 250.0, 250.0),     // periodcentered
            (0xDF, 611.0, 611.0, 500.0, 556.0),     // germandbls
            (0xE9, 556.0, 556.0, 444.0, 444.0),     // eacute
        ];
        let faces: [(&str, usize); 4] = [
            ("Helvetica", 1),
            ("Helvetica-Bold", 2),
            ("Times-Roman", 3),
            ("Times-Bold", 4),
        ];
        for (face, slot) in faces {
            let doc = lopdf::Document::with_version("1.7");
            let mut dict = lopdf::Dictionary::new();
            dict.set("Subtype", Object::Name(b"Type1".to_vec()));
            dict.set("BaseFont", Object::Name(face.as_bytes().to_vec()));
            // Explicit WinAnsiEncoding: these expectations are the
            // WinAnsi-named glyph widths, independent of the
            // built-in-encoding default for a missing /Encoding
            // (pinned separately below).
            dict.set("Encoding", Object::Name(b"WinAnsiEncoding".to_vec()));
            let widths = font_widths_for_dict(&doc, &dict);
            for case in &cases {
                let expected = [0.0, case.1, case.2, case.3, case.4][slot];
                assert_eq!(
                    widths[usize::from(case.0)],
                    expected,
                    "{face} WinAnsi code {:#04X} width",
                    case.0
                );
            }
        }
        // NO /Encoding at all: the text faces' built-in encoding
        // is StandardEncoding, so each code takes the width of the
        // STANDARD-named glyph (AFM rows by name), not WinAnsi's.
        // Codes 39/96 are the sharpest discriminator (`'`/`` ` ``
        // are curly quotes in Standard: 222 in Helvetica, not the
        // WinAnsi 191/333); 169 is `quotesingle` in Standard vs
        // `copyright` in WinAnsi; 174/175 are the fi/fl ligatures.
        // (code, Helvetica, Helvetica-Bold, Times-Roman, Times-Bold)
        let builtin_cases: [(u8, f64, f64, f64, f64); 10] = [
            (39, 222.0, 278.0, 333.0, 333.0),      // quoteright
            (96, 222.0, 278.0, 333.0, 333.0),      // quoteleft
            (169, 191.0, 238.0, 180.0, 278.0),     // quotesingle
            (174, 500.0, 611.0, 556.0, 556.0),     // fi
            (175, 500.0, 611.0, 556.0, 556.0),     // fl
            (177, 556.0, 556.0, 500.0, 500.0),     // endash
            (180, 278.0, 278.0, 250.0, 250.0),     // periodcentered
            (183, 350.0, 350.0, 350.0, 350.0),     // bullet
            (188, 1000.0, 1000.0, 1000.0, 1000.0), // ellipsis
            (208, 1000.0, 1000.0, 1000.0, 1000.0), // emdash
        ];
        for (face, slot) in faces {
            let doc = lopdf::Document::with_version("1.7");
            let mut dict = lopdf::Dictionary::new();
            dict.set("Subtype", Object::Name(b"Type1".to_vec()));
            dict.set("BaseFont", Object::Name(face.as_bytes().to_vec()));
            let widths = font_widths_for_dict(&doc, &dict);
            for case in &builtin_cases {
                let expected = [0.0, case.1, case.2, case.3, case.4][slot];
                assert_eq!(
                    widths[usize::from(case.0)],
                    expected,
                    "{face} built-in (Standard) code {:#04X} width",
                    case.0
                );
            }
        }
        // The drawn replacement font is Helvetica/WinAnsi: the
        // direct helper must agree (’ = 222, ‘ = 222, — = 1000).
        assert_eq!(helvetica_width(0x92), 222);
        assert_eq!(helvetica_width(0x91), 222);
        assert_eq!(helvetica_width(0x97), 1000);
        assert_eq!(helvetica_width(b'\''), 191);
        assert_eq!(helvetica_width(b'`'), 333);

        // A font that declares StandardEncoding keeps Standard
        // glyphs at the same codes: 39 = quoteright (222), 96 =
        // quoteleft (222), 174 = fi ligature (500) in Helvetica.
        let doc = lopdf::Document::with_version("1.7");
        let mut dict = lopdf::Dictionary::new();
        dict.set("Subtype", Object::Name(b"Type1".to_vec()));
        dict.set("BaseFont", Object::Name(b"Helvetica".to_vec()));
        dict.set("Encoding", Object::Name(b"StandardEncoding".to_vec()));
        let widths = font_widths_for_dict(&doc, &dict);
        assert_eq!(widths[39], 222.0, "StandardEncoding quotesingle slot");
        assert_eq!(widths[96], 222.0, "StandardEncoding grave slot");
        assert_eq!(widths[174], 500.0, "StandardEncoding fi slot");
        assert_eq!(widths[175], 500.0, "StandardEncoding fl slot");

        // /Differences remap by glyph name: code 39 set to /Euro
        // takes Euro's width (556), not quotesingle's (191).
        let doc = lopdf::Document::with_version("1.7");
        let mut dict = lopdf::Dictionary::new();
        dict.set("Subtype", Object::Name(b"Type1".to_vec()));
        dict.set("BaseFont", Object::Name(b"Helvetica".to_vec()));
        let mut enc = lopdf::Dictionary::new();
        enc.set("Type", Object::Name(b"Encoding".to_vec()));
        enc.set("BaseEncoding", Object::Name(b"WinAnsiEncoding".to_vec()));
        enc.set(
            "Differences",
            Object::Array(vec![
                Object::Integer(39),
                Object::Name(b"Euro".to_vec()),
                Object::Name(b"A".to_vec()),
            ]),
        );
        dict.set("Encoding", Object::Dictionary(enc));
        let widths = font_widths_for_dict(&doc, &dict);
        assert_eq!(widths[39], 556.0, "Differences /Euro at code 39");
        assert_eq!(widths[40], 667.0, "Differences /A at code 40");
    }

    #[test]
    fn n8_crafted_inline_image_without_colorspace_returns_typed_error() {
        // N8: `BI … ID x EI` with no /CS makes lopdf unwrap a
        // missing key inside its inline-image parser. The decode
        // guard in core (`decode_content_guarded`) turns that panic
        // into a typed extraction error, so replace_text surfaces
        // `EditError::Extract` (via the `Ok(Err(e))` arm in
        // `extract_selected_pages`) naming the decode failure and
        // the parser panic — never a propagated panic, and no
        // `EditError::Parse` (which is reserved for panics that
        // escape core's guard).
        let mut content = b"BT /F1 14 Tf 1 0 0 1 72 652 Tm (Status: DRAFT) Tj ET\n".to_vec();
        content.extend_from_slice(b"BI /W 1 /H 1 /BPC 8 ID x EI\n");
        let src = write_pdf("n8bi-src", &build_custom_pdf(&content, None, false));
        let out = temp_path("n8bi-out");
        let result = replace_text(&src, &out, &[rule("DRAFT", "FINAL")], None);
        let err = result.expect_err("crafted inline image must be a typed error, not a panic");
        let reason = match &err {
            EditError::Extract { reason, .. } => reason.clone(),
            other => panic!("expected EditError::Extract, got {other:?}"),
        };
        assert!(
            reason.contains("content stream failed to decode"),
            "error must name the decode failure, got: {reason}"
        );
        assert!(
            reason.contains("panick"),
            "error must name the parser panic cause, got: {reason}"
        );
        assert!(!out.exists(), "no output may be written on extract error");
        let _ = std::fs::remove_file(&src);
    }

    #[test]
    fn same_page_repeated_stream_eae_clones_edited_occurrence_only() {
        // [E A E] on ONE page: A rotates the CTM, so the second
        // drawing of E is vertical text (reported rotated/skipped).
        // Blanking the first occurrence must clone+rewire instead
        // of rewriting E in place, which would also delete the
        // rotated drawing's text while reporting it skipped.
        fn build_eae_pdf() -> (Vec<u8>, ObjectId, ObjectId) {
            let mut doc = lopdf::Document::with_version("1.7");
            let mut font = lopdf::Dictionary::new();
            font.set("Type", Object::Name(b"Font".to_vec()));
            font.set("Subtype", Object::Name(b"Type1".to_vec()));
            font.set("BaseFont", Object::Name(b"Helvetica".to_vec()));
            let font_id = doc.add_object(Object::Dictionary(font));
            let mut font_map = lopdf::Dictionary::new();
            font_map.set("F1", Object::Reference(font_id));
            let mut resources = lopdf::Dictionary::new();
            resources.set("Font", Object::Dictionary(font_map));
            let e_id = doc.add_object(Object::Stream(lopdf::Stream::new(
                lopdf::Dictionary::new(),
                b"BT /F1 14 Tf 1 0 0 1 72 652 Tm (Status: DRAFT) Tj ET\n".to_vec(),
            )));
            let a_id = doc.add_object(Object::Stream(lopdf::Stream::new(
                lopdf::Dictionary::new(),
                b"0 1 -1 0 700 100 cm\n".to_vec(),
            )));
            let mut pages_node = lopdf::Dictionary::new();
            pages_node.set("Type", Object::Name(b"Pages".to_vec()));
            pages_node.set("Count", Object::Integer(1));
            let pages_id = doc.add_object(Object::Dictionary(pages_node));
            let mut page = lopdf::Dictionary::new();
            page.set("Type", Object::Name(b"Page".to_vec()));
            page.set("Parent", Object::Reference(pages_id));
            page.set(
                "Contents",
                Object::Array(vec![
                    Object::Reference(e_id),
                    Object::Reference(a_id),
                    Object::Reference(e_id),
                ]),
            );
            page.set("Resources", Object::Dictionary(resources));
            page.set(
                "MediaBox",
                Object::Array(vec![
                    Object::Integer(0),
                    Object::Integer(0),
                    Object::Integer(612),
                    Object::Integer(792),
                ]),
            );
            let page_id = doc.add_object(Object::Dictionary(page));
            if let Ok(Object::Dictionary(node)) = doc.get_object_mut(pages_id) {
                node.set("Kids", Object::Array(vec![Object::Reference(page_id)]));
            }
            let mut catalog = lopdf::Dictionary::new();
            catalog.set("Type", Object::Name(b"Catalog".to_vec()));
            catalog.set("Pages", Object::Reference(pages_id));
            let catalog_id = doc.add_object(Object::Dictionary(catalog));
            doc.trailer.set("Root", Object::Reference(catalog_id));
            let mut buf = Vec::new();
            doc.save_to(&mut buf).expect("build [E A E] pdf");
            (buf, e_id, a_id)
        }

        let (bytes, e_id, a_id) = build_eae_pdf();
        let src = write_pdf("eae-src", &bytes);
        let before = extracted(&src);
        assert_eq!(before.matches("DRAFT").count(), 2, "fixture: {before:?}");
        let out = temp_path("eae-out");
        let report = replace_text(&src, &out, &[rule("DRAFT", "FINAL")], None).expect("replace");
        assert_eq!(report.replaced.len(), 1, "{report:?}");
        assert_eq!(report.replaced[0].page, 1, "{report:?}");
        let after = extracted(&out);
        assert_eq!(
            after.matches("FINAL").count(),
            1,
            "exactly the edited occurrence is retyped: {after:?}"
        );
        assert_eq!(
            after.matches("DRAFT").count(),
            1,
            "the rotated repeat drawing must keep its text: {after:?}"
        );
        // Object graph: slot 0 rewired to a clone, slots 1/2 keep
        // the original stream ids.
        let doc = lopdf::Document::load(&out).expect("reload output");
        let page_id = *doc.get_pages().get(&1).expect("page 1");
        let contents = doc
            .get_dictionary(page_id)
            .expect("page dict")
            .get(b"Contents")
            .expect("contents")
            .clone();
        let slots: Vec<ObjectId> = match contents {
            Object::Array(items) => items.iter().filter_map(|o| o.as_reference().ok()).collect(),
            other => panic!("expected contents array, got {other:?}"),
        };
        assert_eq!(slots.len(), 4, "3 edited slots + paint stream: {slots:?}");
        assert_ne!(slots[0], e_id, "edited slot must be a clone: {slots:?}");
        assert_ne!(
            slots[0], slots[2],
            "clone must differ from original: {slots:?}"
        );
        assert_eq!(slots[1], a_id, "middle stream untouched: {slots:?}");
        assert_eq!(slots[2], e_id, "repeated slot keeps original: {slots:?}");
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn cyclic_contents_on_unselected_page_does_not_block_replace() {
        // Page 2's /Contents is a self-referencing array. Replacing
        // on page 1 only must succeed: unselected pages' contents
        // are never validated/parsed by replace_text.
        fn build_cyclic_second_page_pdf() -> Vec<u8> {
            let mut doc = lopdf::Document::with_version("1.7");
            let mut font = lopdf::Dictionary::new();
            font.set("Type", Object::Name(b"Font".to_vec()));
            font.set("Subtype", Object::Name(b"Type1".to_vec()));
            font.set("BaseFont", Object::Name(b"Helvetica".to_vec()));
            let font_id = doc.add_object(Object::Dictionary(font));
            let mut font_map = lopdf::Dictionary::new();
            font_map.set("F1", Object::Reference(font_id));
            let mut resources = lopdf::Dictionary::new();
            resources.set("Font", Object::Dictionary(font_map));
            let content_id = doc.add_object(Object::Stream(lopdf::Stream::new(
                lopdf::Dictionary::new(),
                b"BT /F1 14 Tf 1 0 0 1 72 652 Tm (Status: DRAFT) Tj ET\n".to_vec(),
            )));
            // Self-referencing contents array for page 2.
            let cyc_id = doc.add_object(Object::Array(Vec::new()));
            if let Ok(Object::Array(items)) = doc.get_object_mut(cyc_id) {
                items.push(Object::Reference(cyc_id));
            }
            let mut pages_node = lopdf::Dictionary::new();
            pages_node.set("Type", Object::Name(b"Pages".to_vec()));
            pages_node.set("Count", Object::Integer(2));
            let pages_id = doc.add_object(Object::Dictionary(pages_node));
            let mut kids = Vec::new();
            for contents in [Object::Reference(content_id), Object::Reference(cyc_id)] {
                let mut page = lopdf::Dictionary::new();
                page.set("Type", Object::Name(b"Page".to_vec()));
                page.set("Parent", Object::Reference(pages_id));
                page.set("Contents", contents);
                page.set("Resources", Object::Dictionary(resources.clone()));
                page.set(
                    "MediaBox",
                    Object::Array(vec![
                        Object::Integer(0),
                        Object::Integer(0),
                        Object::Integer(612),
                        Object::Integer(792),
                    ]),
                );
                kids.push(Object::Reference(doc.add_object(Object::Dictionary(page))));
            }
            if let Ok(Object::Dictionary(node)) = doc.get_object_mut(pages_id) {
                node.set("Kids", Object::Array(kids));
            }
            let mut catalog = lopdf::Dictionary::new();
            catalog.set("Type", Object::Name(b"Catalog".to_vec()));
            catalog.set("Pages", Object::Reference(pages_id));
            let catalog_id = doc.add_object(Object::Dictionary(catalog));
            doc.trailer.set("Root", Object::Reference(catalog_id));
            let mut buf = Vec::new();
            doc.save_to(&mut buf).expect("build cyclic-page2 pdf");
            buf
        }

        let src = write_pdf("cyc2-src", &build_cyclic_second_page_pdf());
        let out = temp_path("cyc2-out");
        let report =
            replace_text(&src, &out, &[rule("DRAFT", "FINAL")], Some("1")).expect("replace p1");
        assert_eq!(report.replaced.len(), 1, "{report:?}");
        assert_eq!(report.replaced[0].page, 1, "{report:?}");
        // Page 1's joined contents now carry FINAL (paint stream)
        // and no longer carry the original DRAFT run (raw bytes:
        // whole-document extraction is not used here because page
        // 2's cyclic contents are not core's concern in this test).
        let joined = all_page_content(&out);
        let text = String::from_utf8_lossy(&joined);
        assert!(text.contains("FINAL"), "page 1 retyped: {text:?}");
        assert!(
            !text.contains("(Status: DRAFT)"),
            "page 1 blanked: {text:?}"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn spec_order_two_one_replaces_both_pages() {
        // Round-2 regression: the whole-document extraction path
        // returned pages in document order, but the caller zips
        // them against `selected`, which preserves SPEC order
        // (`parse_page_range("2,1") == [2, 1]`). With distinct
        // baselines per page, the mismatched pairing made both
        // pages skip ("could not locate matching text-showing
        // operator"). Spec "2,1" must replace BOTH pages.
        fn build_two_page_distinct_baselines_pdf() -> Vec<u8> {
            let mut doc = lopdf::Document::with_version("1.7");
            let mut font = lopdf::Dictionary::new();
            font.set("Type", Object::Name(b"Font".to_vec()));
            font.set("Subtype", Object::Name(b"Type1".to_vec()));
            font.set("BaseFont", Object::Name(b"Helvetica".to_vec()));
            let font_id = doc.add_object(Object::Dictionary(font));
            let mut font_map = lopdf::Dictionary::new();
            font_map.set("F1", Object::Reference(font_id));
            let mut resources = lopdf::Dictionary::new();
            resources.set("Font", Object::Dictionary(font_map));
            let content1_id = doc.add_object(Object::Stream(lopdf::Stream::new(
                lopdf::Dictionary::new(),
                b"BT /F1 14 Tf 1 0 0 1 72 652 Tm (Status: DRAFT) Tj ET\n".to_vec(),
            )));
            let content2_id = doc.add_object(Object::Stream(lopdf::Stream::new(
                lopdf::Dictionary::new(),
                b"BT /F1 14 Tf 1 0 0 1 72 500 Tm (Status: DRAFT) Tj ET\n".to_vec(),
            )));
            let mut pages_node = lopdf::Dictionary::new();
            pages_node.set("Type", Object::Name(b"Pages".to_vec()));
            pages_node.set("Count", Object::Integer(2));
            let pages_id = doc.add_object(Object::Dictionary(pages_node));
            let mut kids = Vec::new();
            for contents in [
                Object::Reference(content1_id),
                Object::Reference(content2_id),
            ] {
                let mut page = lopdf::Dictionary::new();
                page.set("Type", Object::Name(b"Page".to_vec()));
                page.set("Parent", Object::Reference(pages_id));
                page.set("Contents", contents);
                page.set("Resources", Object::Dictionary(resources.clone()));
                page.set(
                    "MediaBox",
                    Object::Array(vec![
                        Object::Integer(0),
                        Object::Integer(0),
                        Object::Integer(612),
                        Object::Integer(792),
                    ]),
                );
                kids.push(Object::Reference(doc.add_object(Object::Dictionary(page))));
            }
            if let Ok(Object::Dictionary(node)) = doc.get_object_mut(pages_id) {
                node.set("Kids", Object::Array(kids));
            }
            let mut catalog = lopdf::Dictionary::new();
            catalog.set("Type", Object::Name(b"Catalog".to_vec()));
            catalog.set("Pages", Object::Reference(pages_id));
            let catalog_id = doc.add_object(Object::Dictionary(catalog));
            doc.trailer.set("Root", Object::Reference(catalog_id));
            let mut buf = Vec::new();
            doc.save_to(&mut buf).expect("build two-page pdf");
            buf
        }

        let src = write_pdf("spec21-src", &build_two_page_distinct_baselines_pdf());
        let before = extracted(&src);
        assert_eq!(before.matches("DRAFT").count(), 2, "fixture: {before:?}");
        let out = temp_path("spec21-out");
        let report =
            replace_text(&src, &out, &[rule("DRAFT", "FINAL")], Some("2,1")).expect("replace");
        let mut replaced_pages: Vec<usize> = report.replaced.iter().map(|r| r.page).collect();
        replaced_pages.sort_unstable();
        assert_eq!(
            replaced_pages,
            vec![1, 2],
            "spec \"2,1\" must replace both pages: {report:?}"
        );
        assert_eq!(
            report.skipped.len(),
            0,
            "no page may skip on spec-order pairing: {report:?}"
        );
        let after = extracted(&out);
        assert_eq!(after.matches("FINAL").count(), 2, "both retyped: {after:?}");
        assert_eq!(
            after.matches("DRAFT").count(),
            0,
            "no original left: {after:?}"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn glyph_gaps_multiply_divide_and_helvetica_oblique_ligatures() {
        // AFM by-name widths for glyphs the name table missed:
        // `multiply`/`divide` (no WinAnsi/Standard code in the
        // tables this crate carries) and Helvetica-Oblique's
        // fi/fl/lslash. Driven through /Differences so the lookup
        // path under test is glyph-name resolution. Expected
        // values are the URW AFM rows: NimbusSans-* multiply /
        // divide 584; NimbusRoman-Regular 564, -Bold 570,
        // -Italic 675; NimbusSans-Italic fi/fl 500, lslash 222.
        fn diff_widths(face: &str, glyphs: &[&str]) -> Vec<f64> {
            let doc = lopdf::Document::with_version("1.7");
            let mut dict = lopdf::Dictionary::new();
            dict.set("Subtype", Object::Name(b"Type1".to_vec()));
            dict.set("BaseFont", Object::Name(face.as_bytes().to_vec()));
            let mut enc = lopdf::Dictionary::new();
            enc.set("BaseEncoding", Object::Name(b"WinAnsiEncoding".to_vec()));
            let mut diffs = vec![Object::Integer(65)];
            for g in glyphs {
                diffs.push(Object::Name(g.as_bytes().to_vec()));
            }
            enc.set("Differences", Object::Array(diffs));
            dict.set("Encoding", Object::Dictionary(enc));
            let widths = font_widths_for_dict(&doc, &dict);
            glyphs
                .iter()
                .enumerate()
                .map(|(i, _)| widths[65 + i])
                .collect()
        }
        assert_eq!(
            diff_widths("Helvetica", &["multiply", "divide"]),
            vec![584.0, 584.0],
            "Helvetica multiply/divide"
        );
        assert_eq!(
            diff_widths("Helvetica-Bold", &["multiply", "divide"]),
            vec![584.0, 584.0],
            "Helvetica-Bold multiply/divide"
        );
        assert_eq!(
            diff_widths("Times-Roman", &["multiply", "divide"]),
            vec![564.0, 564.0],
            "Times-Roman multiply/divide"
        );
        assert_eq!(
            diff_widths("Times-Bold", &["multiply", "divide"]),
            vec![570.0, 570.0],
            "Times-Bold multiply/divide"
        );
        assert_eq!(
            diff_widths("Times-Italic", &["multiply", "divide"]),
            vec![675.0, 675.0],
            "Times-Italic multiply/divide"
        );
        assert_eq!(
            diff_widths("Helvetica-Oblique", &["fi", "fl", "lslash"]),
            vec![500.0, 500.0, 222.0],
            "Helvetica-Oblique fi/fl/lslash"
        );
    }

    #[test]
    fn no_encoding_symbol_and_zapfdingbats_use_their_own_widths() {
        // Symbol / ZapfDingbats have font-specific built-in
        // encodings; with no /Encoding they must NOT fall through
        // to Helvetica metrics. Widths are the URW AFM rows keyed
        // by the built-in code (StandardSymbolsPS / D050000L):
        // Symbol alpha (97) 631, Alpha (65) 722, universal (34)
        // 713, multiply (180) 549; ZapfDingbats a1 (33) 974,
        // a10 (65) 692, space (32) 278.
        fn plain_widths(face: &str) -> FontWidths {
            let doc = lopdf::Document::with_version("1.7");
            let mut dict = lopdf::Dictionary::new();
            dict.set("Subtype", Object::Name(b"Type1".to_vec()));
            dict.set("BaseFont", Object::Name(face.as_bytes().to_vec()));
            font_widths_for_dict(&doc, &dict)
        }
        let symbol = plain_widths("Symbol");
        assert_eq!(symbol[97], 631.0, "Symbol alpha");
        assert_eq!(symbol[65], 722.0, "Symbol Alpha");
        assert_eq!(symbol[34], 713.0, "Symbol universal");
        assert_eq!(symbol[180], 549.0, "Symbol multiply");
        let zapf = plain_widths("ZapfDingbats");
        assert_eq!(zapf[33], 974.0, "ZapfDingbats a1");
        assert_eq!(zapf[65], 692.0, "ZapfDingbats a10");
        assert_eq!(zapf[32], 278.0, "ZapfDingbats space");
        // /Differences on a Symbol font resolves SYMBOL glyph
        // names: code 68 remapped to /multiply takes 549.
        let doc = lopdf::Document::with_version("1.7");
        let mut dict = lopdf::Dictionary::new();
        dict.set("Subtype", Object::Name(b"Type1".to_vec()));
        dict.set("BaseFont", Object::Name(b"Symbol".to_vec()));
        let mut enc = lopdf::Dictionary::new();
        enc.set(
            "Differences",
            Object::Array(vec![
                Object::Integer(68),
                Object::Name(b"multiply".to_vec()),
            ]),
        );
        dict.set("Encoding", Object::Dictionary(enc));
        let widths = font_widths_for_dict(&doc, &dict);
        assert_eq!(widths[68], 549.0, "Symbol /Differences /multiply");
    }

    #[test]
    fn symbol_name_match_only_exact_builtin_symbol_and_zapfdingbats() {
        // N9: only the exact built-in Symbol/ZapfDingbats base
        // fonts (subset prefix stripped, style suffix normalised
        // away) get those metrics. A font merely containing
        // "symbol" (/SegoeUISymbol) must use the WinAnsi/base-14
        // family table even with an explicit WinAnsiEncoding.
        fn widths_for(doc: &lopdf::Document, face: &str, winansi: bool) -> FontWidths {
            let mut dict = lopdf::Dictionary::new();
            dict.set("Subtype", Object::Name(b"Type1".to_vec()));
            dict.set("BaseFont", Object::Name(face.as_bytes().to_vec()));
            if winansi {
                dict.set("Encoding", Object::Name(b"WinAnsiEncoding".to_vec()));
            }
            font_widths_for_dict(doc, &dict)
        }
        let doc = lopdf::Document::with_version("1.7");
        // Helvetica WinAnsi 'a' (97) is 556; Symbol alpha is 631.
        let segoe = widths_for(&doc, "SegoeUISymbol", true);
        assert_eq!(
            segoe[97], 556.0,
            "/SegoeUISymbol + WinAnsiEncoding must not take Symbol metrics"
        );
        assert_eq!(
            widths_for(&doc, "SegoeUISymbol", false)[97],
            556.0,
            "/SegoeUISymbol with no /Encoding must not take Symbol metrics"
        );
        assert_eq!(base14_face_of("SegoeUISymbol"), Base14Face::Helvetica);
        assert_eq!(
            builtin_encoding_of("SegoeUISymbol"),
            BuiltinEncoding::WinAnsi,
            "face and encoding lookup must agree on /SegoeUISymbol"
        );
        // The real built-ins keep their tables.
        assert_eq!(widths_for(&doc, "Symbol", false)[97], 631.0, "Symbol alpha");
        // N11: /SymbolMT is the Monotype Symbol face, not a
        // generic text face — it (and its style variants) must
        // take Symbol metrics and the Symbol built-in encoding,
        // exactly like /Symbol itself.
        assert_eq!(
            widths_for(&doc, "SymbolMT", false)[97],
            631.0,
            "SymbolMT alpha must use Symbol metrics"
        );
        assert_eq!(
            base14_face_of("SymbolMT"),
            Base14Face::Symbol,
            "SymbolMT must resolve to the Symbol face"
        );
        assert_eq!(
            builtin_encoding_of("SymbolMT"),
            BuiltinEncoding::Symbol,
            "face and encoding lookup must agree on /SymbolMT"
        );
        for variant in [
            "ABCDEF+SymbolMT",
            "SymbolMTBold",
            "SymbolMT-BoldOblique",
            "SymbolMTItalic",
        ] {
            assert_eq!(
                widths_for(&doc, variant, false)[97],
                631.0,
                "{variant} must use Symbol metrics"
            );
            assert_eq!(
                base14_face_of(variant),
                Base14Face::Symbol,
                "{variant} must resolve to the Symbol face"
            );
            assert_eq!(
                builtin_encoding_of(variant),
                BuiltinEncoding::Symbol,
                "face and encoding lookup must agree on {variant}"
            );
        }
        assert_eq!(
            widths_for(&doc, "ABCDEF+Symbol", false)[97],
            631.0,
            "subset-prefixed Symbol alpha"
        );
        assert_eq!(
            widths_for(&doc, "Symbol,Bold", false)[97],
            631.0,
            "Symbol,Bold alpha"
        );
        assert_eq!(builtin_encoding_of("Symbol,Bold"), BuiltinEncoding::Symbol);
        assert_eq!(base14_face_of("ZapfDingbats"), Base14Face::ZapfDingbats);
        assert_ne!(
            base14_face_of("FooZapfDingbats"),
            Base14Face::ZapfDingbats,
            "a name merely containing ZapfDingbats is not the built-in"
        );
        assert_eq!(
            builtin_encoding_of("FooZapfDingbats"),
            BuiltinEncoding::WinAnsi
        );
        assert_ne!(
            base14_face_of("Symbola"),
            Base14Face::Symbol,
            "Symbola merely starts with Symbol; it is not the built-in"
        );
    }

    #[test]
    fn fraction_widths_match_adobe_base14_at_standard_code_a4() {
        // StandardEncoding code 0xA4 (164) is /fraction. The
        // Adobe base-14 AFM metrics (the defining metrics for
        // the base-14 faces, as in pdf-extract's
        // AdobeStandardEncoding tables) give WX 167 for all
        // four Helvetica faces and all four Times faces, and
        // WX 600 for the Courier faces.
        // Reached here through the no-/Encoding built-in
        // StandardEncoding remap.
        fn plain_widths(face: &str) -> FontWidths {
            let doc = lopdf::Document::with_version("1.7");
            let mut dict = lopdf::Dictionary::new();
            dict.set("Subtype", Object::Name(b"Type1".to_vec()));
            dict.set("BaseFont", Object::Name(face.as_bytes().to_vec()));
            font_widths_for_dict(&doc, &dict)
        }
        for face in [
            "Helvetica",
            "Helvetica-Oblique",
            "Helvetica-Bold",
            "Helvetica-BoldOblique",
        ] {
            assert_eq!(plain_widths(face)[0xA4], 167.0, "{face} fraction");
        }
        for face in [
            "Times-Roman",
            "Times-Bold",
            "Times-Italic",
            "Times-BoldItalic",
        ] {
            assert_eq!(plain_widths(face)[0xA4], 167.0, "{face} fraction");
        }
    }

    #[test]
    fn orphaned_shared_stream_original_pruned_when_every_occurrence_edited() {
        // Both pages draw ONE shared stream. Editing both pages
        // clones twice; the original then has no referrer and its
        // old text must not survive in the saved file. Editing
        // only page 1 keeps the original (page 2 still draws it).
        fn build() -> (Vec<u8>, ObjectId) {
            let mut doc = lopdf::Document::with_version("1.7");
            let mut font = lopdf::Dictionary::new();
            font.set("Type", Object::Name(b"Font".to_vec()));
            font.set("Subtype", Object::Name(b"Type1".to_vec()));
            font.set("BaseFont", Object::Name(b"Helvetica".to_vec()));
            let font_id = doc.add_object(Object::Dictionary(font));
            let mut font_map = lopdf::Dictionary::new();
            font_map.set("F1", Object::Reference(font_id));
            let mut resources = lopdf::Dictionary::new();
            resources.set("Font", Object::Dictionary(font_map));
            let content_id = doc.add_object(Object::Stream(lopdf::Stream::new(
                lopdf::Dictionary::new(),
                b"BT /F1 14 Tf 1 0 0 1 72 652 Tm (Status: DRAFT) Tj ET\n".to_vec(),
            )));
            let mut pages_node = lopdf::Dictionary::new();
            pages_node.set("Type", Object::Name(b"Pages".to_vec()));
            pages_node.set("Count", Object::Integer(2));
            let pages_id = doc.add_object(Object::Dictionary(pages_node));
            let mut kids = Vec::new();
            for _ in 0..2 {
                let mut page = lopdf::Dictionary::new();
                page.set("Type", Object::Name(b"Page".to_vec()));
                page.set("Parent", Object::Reference(pages_id));
                page.set("Contents", Object::Reference(content_id));
                page.set("Resources", Object::Dictionary(resources.clone()));
                page.set(
                    "MediaBox",
                    Object::Array(vec![
                        Object::Integer(0),
                        Object::Integer(0),
                        Object::Integer(612),
                        Object::Integer(792),
                    ]),
                );
                kids.push(Object::Reference(doc.add_object(Object::Dictionary(page))));
            }
            if let Ok(Object::Dictionary(node)) = doc.get_object_mut(pages_id) {
                node.set("Kids", Object::Array(kids));
            }
            let mut catalog = lopdf::Dictionary::new();
            catalog.set("Type", Object::Name(b"Catalog".to_vec()));
            catalog.set("Pages", Object::Reference(pages_id));
            let catalog_id = doc.add_object(Object::Dictionary(catalog));
            doc.trailer.set("Root", Object::Reference(catalog_id));
            let mut buf = Vec::new();
            doc.save_to(&mut buf).expect("build shared pdf");
            (buf, content_id)
        }

        fn build_ee() -> (Vec<u8>, ObjectId) {
            let mut doc = lopdf::Document::with_version("1.7");
            let mut font = lopdf::Dictionary::new();
            font.set("Type", Object::Name(b"Font".to_vec()));
            font.set("Subtype", Object::Name(b"Type1".to_vec()));
            font.set("BaseFont", Object::Name(b"Helvetica".to_vec()));
            let font_id = doc.add_object(Object::Dictionary(font));
            let mut font_map = lopdf::Dictionary::new();
            font_map.set("F1", Object::Reference(font_id));
            let mut resources = lopdf::Dictionary::new();
            resources.set("Font", Object::Dictionary(font_map));
            let e_id = doc.add_object(Object::Stream(lopdf::Stream::new(
                lopdf::Dictionary::new(),
                b"BT /F1 14 Tf 1 0 0 1 72 652 Tm (Status: DRAFT) Tj ET\n".to_vec(),
            )));
            // Translation between the two drawings: the second
            // occurrence sits 100pt lower, so both are claimable
            // (identical positions would be ambiguous).
            let t_id = doc.add_object(Object::Stream(lopdf::Stream::new(
                lopdf::Dictionary::new(),
                b"1 0 0 1 0 -100 cm\n".to_vec(),
            )));
            let mut pages_node = lopdf::Dictionary::new();
            pages_node.set("Type", Object::Name(b"Pages".to_vec()));
            pages_node.set("Count", Object::Integer(1));
            let pages_id = doc.add_object(Object::Dictionary(pages_node));
            let mut page = lopdf::Dictionary::new();
            page.set("Type", Object::Name(b"Page".to_vec()));
            page.set("Parent", Object::Reference(pages_id));
            page.set(
                "Contents",
                Object::Array(vec![
                    Object::Reference(e_id),
                    Object::Reference(t_id),
                    Object::Reference(e_id),
                ]),
            );
            page.set("Resources", Object::Dictionary(resources));
            page.set(
                "MediaBox",
                Object::Array(vec![
                    Object::Integer(0),
                    Object::Integer(0),
                    Object::Integer(612),
                    Object::Integer(792),
                ]),
            );
            let page_id = doc.add_object(Object::Dictionary(page));
            if let Ok(Object::Dictionary(node)) = doc.get_object_mut(pages_id) {
                node.set("Kids", Object::Array(vec![Object::Reference(page_id)]));
            }
            let mut catalog = lopdf::Dictionary::new();
            catalog.set("Pages", Object::Reference(pages_id));
            let catalog_id = doc.add_object(Object::Dictionary(catalog));
            doc.trailer.set("Root", Object::Reference(catalog_id));
            let mut buf = Vec::new();
            doc.save_to(&mut buf).expect("build [E E] pdf");
            (buf, e_id)
        }

        let (bytes, content_id) = build();
        let src = write_pdf("orphan-src", &bytes);
        assert_eq!(extracted(&src).matches("DRAFT").count(), 2, "fixture");

        // Both pages edited: no old text anywhere. (The original
        // object may legitimately remain when the second page's
        // turn rewrites it in place after the first page cloned —
        // page processing order is unspecified — but then it holds
        // the BLANKED content, never the old text.)
        let out = temp_path("orphan-both-out");
        let report =
            replace_text(&src, &out, &[rule("DRAFT", "FINAL")], None).expect("replace both");
        assert_eq!(report.replaced.len(), 2, "{report:?}");
        let after = extracted(&out);
        assert_eq!(after.matches("FINAL").count(), 2, "both retyped: {after:?}");
        assert_eq!(after.matches("DRAFT").count(), 0, "no old text: {after:?}");
        {
            let doc = lopdf::Document::load(&out).expect("reload output");
            if let Ok(Object::Stream(s)) = doc.get_object(content_id) {
                let raw_bytes = s.decompressed_content().expect("decompress");
                let raw = String::from_utf8_lossy(&raw_bytes);
                assert!(
                    !raw.contains("(Status: DRAFT)"),
                    "surviving original must hold blanked content, got {raw:?}"
                );
            }
        }
        let _ = std::fs::remove_file(&out);

        // Page 1 only: original must survive for page 2.
        let out = temp_path("orphan-one-out");
        let report =
            replace_text(&src, &out, &[rule("DRAFT", "FINAL")], Some("1")).expect("replace p1");
        assert_eq!(report.replaced.len(), 1, "{report:?}");
        let doc = lopdf::Document::load(&out).expect("reload output");
        assert!(
            doc.objects.contains_key(&content_id),
            "original shared stream must be kept while page 2 still draws it"
        );
        drop(doc);

        // Same page, repeated stream, EVERY occurrence edited —
        // the shape the orphan defect names: [E T E] both E slots
        // are cloned (repeated_on_page; T translates the second
        // drawing 100pt down so both occurrences claim), so the
        // original has no referrer left and must be pruned
        // (holding the old text verbatim if it survives).
        let (ee_bytes, ee_id) = build_ee();
        let ee_src = write_pdf("orphan-ee-src", &ee_bytes);
        assert_eq!(
            extracted(&ee_src).matches("DRAFT").count(),
            2,
            "[E E] fixture"
        );
        let ee_out = temp_path("orphan-ee-out");
        let report =
            replace_text(&ee_src, &ee_out, &[rule("DRAFT", "FINAL")], None).expect("replace [E E]");
        assert_eq!(report.replaced.len(), 2, "{report:?}");
        let doc = lopdf::Document::load(&ee_out).expect("reload [E E] output");
        assert!(
            !doc.objects.contains_key(&ee_id),
            "original stream must be pruned when every repeated occurrence is cloned away"
        );
        drop(doc);
        let after = extracted(&ee_out);
        assert_eq!(after.matches("FINAL").count(), 2, "both retyped: {after:?}");
        assert_eq!(after.matches("DRAFT").count(), 0, "no old text: {after:?}");
        let _ = std::fs::remove_file(&ee_src);
        let _ = std::fs::remove_file(&ee_out);

        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn sharing_check_unreadable_unselected_page_counts_as_sharing() {
        // Both sides of `stream_shared_with_other_page`: a
        // readable other page sharing the stream -> true; a
        // readable other page with its own stream -> false; an
        // UNREADABLE (cyclic) other page -> true (fail-closed:
        // clone, never rewrite a stream we cannot prove unshared).
        fn build_doc(
            other_contents: Object,
            share_stream: bool,
        ) -> (lopdf::Document, ObjectId, ObjectId) {
            let mut doc = lopdf::Document::with_version("1.7");
            let stream_id = doc.add_object(Object::Stream(lopdf::Stream::new(
                lopdf::Dictionary::new(),
                b"BT /F1 14 Tf (x) Tj ET\n".to_vec(),
            )));
            let mut pages_node = lopdf::Dictionary::new();
            pages_node.set("Type", Object::Name(b"Pages".to_vec()));
            pages_node.set("Count", Object::Integer(2));
            let pages_id = doc.add_object(Object::Dictionary(pages_node));
            let mut kids = Vec::new();
            let other = if share_stream {
                Object::Reference(stream_id)
            } else {
                other_contents
            };
            for contents in [Object::Reference(stream_id), other] {
                let mut page = lopdf::Dictionary::new();
                page.set("Type", Object::Name(b"Page".to_vec()));
                page.set("Parent", Object::Reference(pages_id));
                page.set("Contents", contents);
                kids.push(Object::Reference(doc.add_object(Object::Dictionary(page))));
            }
            if let Ok(Object::Dictionary(node)) = doc.get_object_mut(pages_id) {
                node.set("Kids", Object::Array(kids.clone()));
            }
            let mut catalog = lopdf::Dictionary::new();
            catalog.set("Pages", Object::Reference(pages_id));
            let catalog_id = doc.add_object(Object::Dictionary(catalog));
            doc.trailer.set("Root", Object::Reference(catalog_id));
            let first_page = kids[0].as_reference().expect("page1 ref");
            (doc, first_page, stream_id)
        }

        // Readable + sharing -> true.
        let (mut doc, page1, stream) = build_doc(Object::Null, true);
        assert!(
            stream_shared_with_other_page(&mut doc, page1, stream).expect("sharing check"),
            "readable sharing page"
        );
        // Readable + own stream -> false (constructed directly).
        let mut doc3 = lopdf::Document::with_version("1.7");
        let shared = doc3.add_object(Object::Stream(lopdf::Stream::new(
            lopdf::Dictionary::new(),
            b"BT (x) Tj ET\n".to_vec(),
        )));
        let own = doc3.add_object(Object::Stream(lopdf::Stream::new(
            lopdf::Dictionary::new(),
            b"BT (y) Tj ET\n".to_vec(),
        )));
        let mut pnode = lopdf::Dictionary::new();
        pnode.set("Type", Object::Name(b"Pages".to_vec()));
        pnode.set("Count", Object::Integer(2));
        let pnode_id = doc3.add_object(Object::Dictionary(pnode));
        let mut kids = Vec::new();
        for contents in [Object::Reference(shared), Object::Reference(own)] {
            let mut page = lopdf::Dictionary::new();
            page.set("Type", Object::Name(b"Page".to_vec()));
            page.set("Parent", Object::Reference(pnode_id));
            page.set("Contents", contents);
            kids.push(Object::Reference(doc3.add_object(Object::Dictionary(page))));
        }
        if let Ok(Object::Dictionary(node)) = doc3.get_object_mut(pnode_id) {
            node.set("Kids", Object::Array(kids.clone()));
        }
        let mut catalog = lopdf::Dictionary::new();
        catalog.set("Pages", Object::Reference(pnode_id));
        let catalog_id = doc3.add_object(Object::Dictionary(catalog));
        doc3.trailer.set("Root", Object::Reference(catalog_id));
        let page1 = kids[0].as_reference().expect("page1 ref");
        assert!(
            !stream_shared_with_other_page(&mut doc3, page1, shared).expect("sharing check"),
            "readable non-sharing page"
        );
        let _ = (page1, stream);

        // Unreadable (cyclic) other page -> true (fail-closed).
        let mut doc4 = lopdf::Document::with_version("1.7");
        let shared = doc4.add_object(Object::Stream(lopdf::Stream::new(
            lopdf::Dictionary::new(),
            b"BT (x) Tj ET\n".to_vec(),
        )));
        let cyc = doc4.add_object(Object::Array(Vec::new()));
        if let Ok(Object::Array(items)) = doc4.get_object_mut(cyc) {
            items.push(Object::Reference(cyc));
        }
        let mut pnode = lopdf::Dictionary::new();
        pnode.set("Type", Object::Name(b"Pages".to_vec()));
        pnode.set("Count", Object::Integer(2));
        let pnode_id = doc4.add_object(Object::Dictionary(pnode));
        let mut kids = Vec::new();
        for contents in [Object::Reference(shared), Object::Reference(cyc)] {
            let mut page = lopdf::Dictionary::new();
            page.set("Type", Object::Name(b"Page".to_vec()));
            page.set("Parent", Object::Reference(pnode_id));
            page.set("Contents", contents);
            kids.push(Object::Reference(doc4.add_object(Object::Dictionary(page))));
        }
        if let Ok(Object::Dictionary(node)) = doc4.get_object_mut(pnode_id) {
            node.set("Kids", Object::Array(kids.clone()));
        }
        let mut catalog = lopdf::Dictionary::new();
        catalog.set("Pages", Object::Reference(pnode_id));
        let catalog_id = doc4.add_object(Object::Dictionary(catalog));
        doc4.trailer.set("Root", Object::Reference(catalog_id));
        let page1 = kids[0].as_reference().expect("page1 ref");
        assert!(
            stream_shared_with_other_page(&mut doc4, page1, shared).expect("sharing check"),
            "unreadable unselected page must count as sharing"
        );
    }

    #[test]
    fn spec_order_fallback_path_two_one_with_broken_third_page() {
        // Fallback path counterpart of `spec_order_two_one_…`:
        // page 3's cyclic /Contents makes WHOLE-document
        // extraction fail, so extraction goes through the
        // selected-pages-only serialisation. Spec "2,1" must
        // still pair page 2's geometry with page 2 (distinct
        // baselines) and replace BOTH pages, in spec order.
        fn build() -> Vec<u8> {
            let mut doc = lopdf::Document::with_version("1.7");
            let mut font = lopdf::Dictionary::new();
            font.set("Type", Object::Name(b"Font".to_vec()));
            font.set("Subtype", Object::Name(b"Type1".to_vec()));
            font.set("BaseFont", Object::Name(b"Helvetica".to_vec()));
            let font_id = doc.add_object(Object::Dictionary(font));
            let mut font_map = lopdf::Dictionary::new();
            font_map.set("F1", Object::Reference(font_id));
            let mut resources = lopdf::Dictionary::new();
            resources.set("Font", Object::Dictionary(font_map));
            let c1 = doc.add_object(Object::Stream(lopdf::Stream::new(
                lopdf::Dictionary::new(),
                b"BT /F1 14 Tf 1 0 0 1 72 652 Tm (Status: DRAFT) Tj ET\n".to_vec(),
            )));
            let c2 = doc.add_object(Object::Stream(lopdf::Stream::new(
                lopdf::Dictionary::new(),
                b"BT /F1 14 Tf 1 0 0 1 72 500 Tm (Status: DRAFT) Tj ET\n".to_vec(),
            )));
            let cyc = doc.add_object(Object::Array(Vec::new()));
            if let Ok(Object::Array(items)) = doc.get_object_mut(cyc) {
                items.push(Object::Reference(cyc));
            }
            let mut pages_node = lopdf::Dictionary::new();
            pages_node.set("Type", Object::Name(b"Pages".to_vec()));
            pages_node.set("Count", Object::Integer(3));
            let pages_id = doc.add_object(Object::Dictionary(pages_node));
            let mut kids = Vec::new();
            for contents in [
                Object::Reference(c1),
                Object::Reference(c2),
                Object::Reference(cyc),
            ] {
                let mut page = lopdf::Dictionary::new();
                page.set("Type", Object::Name(b"Page".to_vec()));
                page.set("Parent", Object::Reference(pages_id));
                page.set("Contents", contents);
                page.set("Resources", Object::Dictionary(resources.clone()));
                page.set(
                    "MediaBox",
                    Object::Array(vec![
                        Object::Integer(0),
                        Object::Integer(0),
                        Object::Integer(612),
                        Object::Integer(792),
                    ]),
                );
                kids.push(Object::Reference(doc.add_object(Object::Dictionary(page))));
            }
            if let Ok(Object::Dictionary(node)) = doc.get_object_mut(pages_id) {
                node.set("Kids", Object::Array(kids));
            }
            let mut catalog = lopdf::Dictionary::new();
            catalog.set("Type", Object::Name(b"Catalog".to_vec()));
            catalog.set("Pages", Object::Reference(pages_id));
            let catalog_id = doc.add_object(Object::Dictionary(catalog));
            doc.trailer.set("Root", Object::Reference(catalog_id));
            let mut buf = Vec::new();
            doc.save_to(&mut buf)
                .expect("build fallback spec-order pdf");
            buf
        }

        let src = write_pdf("specfb-src", &build());
        let out = temp_path("specfb-out");
        let report =
            replace_text(&src, &out, &[rule("DRAFT", "FINAL")], Some("2,1")).expect("replace");
        let replaced_pages: Vec<usize> = report.replaced.iter().map(|r| r.page).collect();
        assert_eq!(
            replaced_pages,
            vec![2, 1],
            "fallback path must keep spec order: {report:?}"
        );
        assert_eq!(report.skipped.len(), 0, "no skips: {report:?}");
        // Page 3's cyclic contents make whole-document extraction
        // unusable on the output too; scan every stream object.
        let doc = lopdf::Document::load(&out).expect("reload output");
        let mut joined = Vec::new();
        for obj in doc.objects.values() {
            if let Object::Stream(s) = obj {
                joined.extend_from_slice(&s.decompressed_content().expect("decompress"));
                joined.push(b'\n');
            }
        }
        let text = String::from_utf8_lossy(&joined);
        assert_eq!(text.matches("FINAL").count(), 2, "both retyped: {text:?}");
        assert_eq!(
            text.matches("(Status: DRAFT)").count(),
            0,
            "no original left: {text:?}"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }
}
