//! Bbox redact-and-retype text replacement.
//!
//! Honest scope: this is NOT a layout rewrite. Occurrences are located
//! with razorpdf-core span geometry (bbox + font size), the matching
//! text-showing operators are blanked in the content stream (so the old
//! string leaves the text layer), an opaque rectangle is painted over
//! the occurrence bbox, and the replacement is drawn as real text
//! (base-14 Helvetica, `Tj`) at the original baseline. Matches that span
//! multiple spans, run rotated/vertical, overflow their bbox, or whose
//! content-stream operator cannot be located (unsupported font
//! encoding) are reported in [`ReplaceReport`] instead of being edited
//! wrongly. The input file is never modified.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use lopdf::content::{Content, Operation};
use lopdf::{Dictionary, Object, ObjectId};
use serde::Serialize;

use crate::{
    add_page_content, add_page_resource, escape_pdf_literal, fmt_num, load, page_box,
    parse_page_range, save, winansi_byte, winansi_bytes, EditError,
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
/// Average glyph advance estimate (fractions of font size), matching
/// razorpdf-core's width estimate for base-14 fonts.
const ADVANCE_ESTIMATE: f64 = 0.55;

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
    baseline_pdf_y: f64,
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
    text.chars().count() as f64 * size * ADVANCE_ESTIMATE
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
/// Width fitting uses the same average-advance estimate as core
/// extraction (`chars * size * 0.55`): without an override the drawn
/// size is `min(original, fits-bbox)`, and a replacement still wider
/// than the bbox at [`MIN_FONT_SIZE`] points is reported in
/// `overflowed` and left untouched.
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
    let pages = razorpdf_core::extractor::extract_document(&bytes, &input.to_string_lossy())
        .map_err(|e| EditError::Extract {
            path: input.to_path_buf(),
            reason: e.to_string(),
        })?;
    let selected = match page_spec {
        Some(spec) => parse_page_range(spec, total)?,
        None => (1..=total).collect(),
    };

    let mut overflowed: Vec<OverflowedReplacement> = Vec::new();
    let mut skipped: Vec<SkippedReplacement> = Vec::new();
    let mut candidates: Vec<Candidate> = Vec::new();

    for &page_no in &selected {
        let Some(page) = pages.get(page_no - 1) else {
            continue;
        };
        for rule in rules {
            collect_page_candidates(
                page_no,
                page,
                rule,
                options,
                &mut candidates,
                &mut overflowed,
                &mut skipped,
            );
        }
    }

    // Blank the originals in the content streams; candidates whose
    // operator cannot be located (or whose text matrix is not the
    // horizontal identity) become skipped (never painted over a
    // still-searchable original).
    let outcomes = blank_candidates(&mut doc, input, &candidates)?;
    let mut replaced: Vec<Replacement> = Vec::new();
    let mut paint_by_page: HashMap<usize, Vec<&Candidate>> = HashMap::new();
    for (candidate, outcome) in candidates.iter().zip(outcomes.iter()) {
        if *outcome == BlankOutcome::Blanked {
            replaced.push(Replacement {
                page: candidate.page,
                bbox: candidate.bbox_tl,
                find: candidate.find.clone(),
                replace: candidate.replace.clone(),
                font_size: candidate.font_size,
            });
            paint_by_page
                .entry(candidate.page)
                .or_default()
                .push(candidate);
        } else {
            let reason = match outcome {
                BlankOutcome::Rotated => {
                    "match is in a rotated or vertical text run \
                     (non-horizontal text matrix); bbox replacement would be wrong"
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
            let page_h = page_box(&doc, page_id)[3];
            let mut content: Vec<u8> = Vec::new();
            for candidate in page_candidates {
                let [x0, y0, x1, y1] = candidate.bbox_tl;
                let rect_y = page_h - y1;
                let rect_h = y1 - y0;
                content.extend_from_slice(
                    format!(
                        "q {} {} {} rg {} {} {} {} re f Q\n",
                        fmt_num(f64::from(fill[0])),
                        fmt_num(f64::from(fill[1])),
                        fmt_num(f64::from(fill[2])),
                        fmt_num(x0),
                        fmt_num(rect_y),
                        fmt_num(x1 - x0),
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
                        fmt_num(x0),
                        fmt_num(candidate.baseline_pdf_y),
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
            add_page_content(&mut doc, page_id, content, false);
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
    rule: &TextRule,
    options: &ReplaceTextOptions,
    candidates: &mut Vec<Candidate>,
    overflowed: &mut Vec<OverflowedReplacement>,
    skipped: &mut Vec<SkippedReplacement>,
) {
    let page_h = f64::from(page.height);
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
            // Sub-bbox proportional to the occurrence's byte range.
            let span_len = span.text.len().max(1) as f64;
            let sub = [
                bbox[0] + (start as f64 / span_len) * width,
                bbox[1],
                bbox[0] + ((start + rule.find.len()) as f64 / span_len) * width,
                bbox[3],
            ];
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
                        let fit =
                            sub_width / (rule.replace.chars().count() as f64 * ADVANCE_ESTIMATE);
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
                // Core span bboxes start at the baseline: y1 (top-left
                // origin) is exactly the baseline.
                baseline_pdf_y: page_h - bbox[3],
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
    /// (`CTM ∘ Tm`): identity exactly for ordinary horizontal text.
    linear: [f64; 4],
}

/// Whether an effective text-matrix linear part is the identity
/// (ordinary horizontal text, translation aside). Any rotation,
/// mirroring or scaling in the matched operator's matrix is not.
fn is_identity_linear(linear: &[f64; 4]) -> bool {
    (linear[0] - 1.0).abs() <= 1e-4
        && linear[1].abs() <= 1e-4
        && linear[2].abs() <= 1e-4
        && (linear[3] - 1.0).abs() <= 1e-4
}

/// Content-stream ids of a page in order (inline streams materialised).
fn page_stream_ids(doc: &mut lopdf::Document, page_id: ObjectId) -> Vec<ObjectId> {
    let contents = match doc.get_dictionary(page_id) {
        Ok(dict) => dict.get(b"Contents").ok().cloned(),
        Err(_) => None,
    };
    let mut ids = Vec::new();
    match contents {
        Some(Object::Reference(id)) => ids.push(id),
        Some(Object::Array(items)) => {
            for item in items {
                match item {
                    Object::Reference(id) => ids.push(id),
                    Object::Stream(stream) => ids.push(doc.add_object(Object::Stream(stream))),
                    _ => {}
                }
            }
        }
        Some(Object::Stream(stream)) => {
            let id = doc.add_object(Object::Stream(stream));
            if let Ok(dict) = doc.get_dictionary_mut(page_id) {
                dict.set("Contents", Object::Reference(id));
            }
            ids.push(id);
        }
        _ => {}
    }
    ids
}

/// Outcome of blanking one candidate against the content streams.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlankOutcome {
    /// Original blanked; the replacement may be painted.
    Blanked,
    /// No matching text-showing operator located; left untouched.
    NotLocated,
    /// Located, but its effective text matrix is not the horizontal
    /// identity (rotated/vertical/mirrored/scaled); left untouched.
    Rotated,
}

/// Blank every candidate in the content streams; returns a
/// per-candidate [`BlankOutcome`] (same order as `candidates`).
fn blank_candidates(
    doc: &mut lopdf::Document,
    input: &Path,
    candidates: &[Candidate],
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
    for (page_no, indices) in &by_page {
        let Some(page_id) = doc.get_pages().get(&(*page_no as u32)).copied() else {
            continue;
        };
        let page_h = page_box(doc, page_id)[3];
        let stream_ids = page_stream_ids(doc, page_id);
        // Decode all streams; scan text-showing ops with graphics/text
        // state carried across streams (PDF semantics).
        let mut contents: Vec<Content> = Vec::with_capacity(stream_ids.len());
        for id in &stream_ids {
            let decoded = doc
                .get_object(*id)
                .ok()
                .and_then(|o| {
                    if let Object::Stream(s) = o {
                        s.decompressed_content().ok()
                    } else {
                        None
                    }
                })
                .and_then(|bytes| Content::decode(&bytes).ok())
                .unwrap_or(Content {
                    operations: Vec::new(),
                });
            contents.push(decoded);
        }
        let shown = scan_shown_text(&contents);
        // Ranges to blank per (stream, op_index).
        let mut blanks: HashMap<(usize, usize), Vec<(usize, usize)>> = HashMap::new();
        for &idx in indices {
            let candidate = &candidates[idx];
            if let Some((hit, range)) = locate(candidate, &shown, page_h) {
                if is_identity_linear(&hit.linear) {
                    blanks
                        .entry((hit.stream, hit.op_index))
                        .or_default()
                        .push(range);
                    outcomes[idx] = BlankOutcome::Blanked;
                } else {
                    // Rotated/vertical/mirrored/scaled run: blanking and
                    // painting horizontally would corrupt it — skip.
                    outcomes[idx] = BlankOutcome::Rotated;
                }
            }
        }
        if blanks.is_empty() {
            continue;
        }
        for (stream_idx, content) in contents.iter_mut().enumerate() {
            let mut touched = false;
            for (op_index, operation) in content.operations.iter_mut().enumerate() {
                let Some(ranges) = blanks.get(&(stream_idx, op_index)) else {
                    continue;
                };
                apply_blanks(operation, ranges);
                touched = true;
            }
            if !touched {
                continue;
            }
            let encoded = content.encode().map_err(|source| EditError::Parse {
                path: input.to_path_buf(),
                source,
            })?;
            if let Ok(Object::Stream(stream)) = doc.get_object_mut(stream_ids[stream_idx]) {
                stream.content = encoded;
                let _ = stream.dict.remove(b"Filter");
                let _ = stream.dict.remove(b"DecodeParms");
                let _ = stream.compress();
            }
        }
    }
    Ok(outcomes)
}

/// Find the shown-text op + byte range matching a candidate.
fn locate<'a>(
    candidate: &Candidate,
    shown: &'a [ShownText],
    page_h: f64,
) -> Option<(&'a ShownText, (usize, usize))> {
    let [x0, y0, x1, y1] = candidate.bbox_tl;
    let ry_low = page_h - y1;
    let ry_high = page_h - y0;
    let tol = candidate.font_size.max(2.0) + 2.0;
    for hit in shown {
        for start in occurrences(&hit.bytes, &candidate.find_bytes) {
            // Advance along the run's own baseline direction so a
            // rotated hit is still located (then classified by its
            // text matrix) instead of missing the bbox test entirely.
            let advance = start as f64 * hit.font_size * ADVANCE_ESTIMATE;
            let approx_x = hit.origin.0 + hit.linear[0] * advance;
            let approx_y = hit.origin.1 + hit.linear[1] * advance;
            if approx_x >= x0 - tol
                && approx_x <= x1 + tol
                && approx_y >= ry_low - tol
                && approx_y <= ry_high + tol
            {
                return Some((hit, (start, start + candidate.find_bytes.len())));
            }
        }
    }
    None
}

/// Replace the given concatenated-byte ranges with spaces in the op's
/// string operand(s), preserving every other byte (and thus layout).
fn apply_blanks(op: &mut Operation, ranges: &[(usize, usize)]) {
    let operand_index = blank_operand_index(op);
    let Some(operand) = op.operands.get_mut(operand_index) else {
        return;
    };
    match operand {
        Object::String(bytes, _) => {
            for &(start, end) in ranges {
                for byte in bytes.iter_mut().take(end).skip(start) {
                    *byte = b' ';
                }
            }
        }
        Object::Array(parts) => {
            let mut offset = 0usize;
            for part in parts.iter_mut() {
                if let Object::String(bytes, _) = part {
                    let part_start = offset;
                    let part_end = offset + bytes.len();
                    for &(start, end) in ranges {
                        let lo = start.max(part_start);
                        let hi = end.min(part_end);
                        if lo < hi {
                            for byte in bytes.iter_mut().take(hi - part_start).skip(lo - part_start)
                            {
                                *byte = b' ';
                            }
                        }
                    }
                    offset = part_end;
                }
            }
        }
        _ => {}
    }
}

fn blank_operand_index(op: &Operation) -> usize {
    if op.operator == "\"" {
        2
    } else {
        0
    }
}

/// Scan decoded streams for text-showing ops, tracking CTM/Tm/Tlm.
fn scan_shown_text(contents: &[Content]) -> Vec<ShownText> {
    let mut out = Vec::new();
    let mut ctm = IDENTITY;
    let mut stack: Vec<Matrix> = Vec::new();
    let mut tm = IDENTITY;
    let mut tlm = IDENTITY;
    let mut font_size: f64 = 0.0;
    let mut leading: f64 = 0.0;
    for (stream_idx, content) in contents.iter().enumerate() {
        for (op_index, op) in content.operations.iter().enumerate() {
            match op.operator.as_str() {
                "q" => stack.push(ctm),
                "Q" => {
                    if let Some(saved) = stack.pop() {
                        ctm = saved;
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
                    ctm = concat(&ctm, &m);
                }
                "BT" => {
                    tm = IDENTITY;
                    tlm = IDENTITY;
                }
                "Tf" if op.operands.len() >= 2 => {
                    font_size = num(&op.operands[1]);
                }
                "TL" if !op.operands.is_empty() => {
                    leading = num(&op.operands[0]);
                }
                "Tm" if op.operands.len() >= 6 => {
                    tm = [
                        num(&op.operands[0]),
                        num(&op.operands[1]),
                        num(&op.operands[2]),
                        num(&op.operands[3]),
                        num(&op.operands[4]),
                        num(&op.operands[5]),
                    ];
                    tlm = tm;
                }
                "Td" | "TD" if op.operands.len() >= 2 => {
                    if op.operator == "TD" {
                        leading = -num(&op.operands[1]);
                    }
                    tlm = concat(&tlm, &translate(num(&op.operands[0]), num(&op.operands[1])));
                    tm = tlm;
                }
                "T*" => {
                    tlm = concat(&tlm, &translate(0.0, -leading));
                    tm = tlm;
                }
                "'" | "\"" => {
                    tlm = concat(&tlm, &translate(0.0, -leading));
                    tm = tlm;
                    record_shown(&mut out, stream_idx, op_index, op, &tm, &ctm, font_size);
                    advance(&mut tm, op, font_size);
                }
                "Tj" | "TJ" => {
                    record_shown(&mut out, stream_idx, op_index, op, &tm, &ctm, font_size);
                    advance(&mut tm, op, font_size);
                }
                _ => {}
            }
        }
    }
    out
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

fn shown_advance(op: &Operation, font_size: f64) -> f64 {
    let bytes = shown_bytes(op);
    let mut advance = bytes.len() as f64 * font_size * ADVANCE_ESTIMATE;
    if op.operator == "TJ" {
        if let Some(Object::Array(parts)) = op.operands.first() {
            for part in parts {
                if let Object::Integer(v) = part {
                    advance -= (*v as f64 / 1000.0) * font_size;
                }
            }
        }
    }
    advance
}

fn record_shown(
    out: &mut Vec<ShownText>,
    stream: usize,
    op_index: usize,
    op: &Operation,
    tm: &Matrix,
    ctm: &Matrix,
    font_size: f64,
) {
    let bytes = shown_bytes(op);
    if bytes.is_empty() {
        return;
    }
    let (ox, oy) = apply(tm, 0.0, 0.0);
    let origin = apply(ctm, ox, oy);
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
        font_size,
        linear,
    });
}

fn advance(tm: &mut Matrix, op: &Operation, font_size: f64) {
    let adv = shown_advance(op, font_size);
    *tm = concat(tm, &translate(adv, 0.0));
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
}
