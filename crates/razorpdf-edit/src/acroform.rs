//! AcroForm inspection and filling.
//!
//! [`list_fields`] walks the catalog `/AcroForm /Fields` tree (including
//! nested kids and merged field/widget dictionaries). [`fill_form`] sets
//! `/V`, generates appearance streams for text/checkbox/radio/dropdown
//! widgets, and optionally flattens widgets into page content.
//!
//! Distinct field objects may share one fully-qualified name; such a
//! name group is filled as one logical field. For a radio group spread
//! over several same-named fields, a text value validates against the
//! exports of the WHOLE group: the field exporting the named value is
//! switched on and every non-matching field in the group is switched
//! off (`/V` and widget `/AS` set to `/Off`). Boolean `true` cannot
//! pick a member of a multi-option radio group (more than one widget
//! or export in the group), so it is a typed error naming the group's
//! accepted exports; boolean `false` clears the whole group.
//!
//! # Limits
//!
//! - Rich-text (`/RV`) fields and widgets carrying custom appearance
//!   streams are out of scope: filling regenerates a simple appearance
//!   (base-14 Helvetica unless an existing `/DA` names a usable font),
//!   so custom widget artwork is replaced.
//! - Flatten fidelity is verified for simple widgets only: widget
//!   appearances are baked into page content as Form XObjects (the
//!   stream's own `/BBox`/`/Matrix` mapping onto the widget `/Rect`,
//!   with the appearance's real `/Resources` travelling with it, so a
//!   name collision with page resources cannot restyle either side).
//!   A field with a value but no `/AP` — or with an EMPTY `/AP`
//!   stream — gets a generated appearance rather than being dropped;
//!   hidden widgets are never baked. "Empty" includes streams that
//!   draw nothing (no painting operator: `/Tx BMC EMC`, `q Q`, …);
//!   `/NeedAppearances true` forces regeneration even of a stale
//!   drawable appearance — except multiline/comb fields whose good
//!   appearance is kept, and empty values, which regenerate as
//!   "draw nothing" instead of baking a stale appearance (0.4.8).
//!   For a valued text/dropdown field the appearance must actually
//!   SHOW a value (non-empty text-showing operator or `Do`);
//!   decoration alone is regenerated. An existing appearance is
//!   baked as-is whatever the value's encoding — the WinAnsi gate
//!   applies only to appearances this run generates, and only to
//!   text/dropdown fields. Appearances are judged in three states
//!   — provably showing, provably empty, or UNKNOWN (undecodable
//!   bytes, including indirect `/Filter` streams and crafted
//!   inline images, an undecodable nested form, a cycle, or an
//!   exhausted budget) — and unknown appearances are never judged
//!   bytes and never a panic. An unknown appearance is never
//!   BLANKED: blanking acts only on a provably showing
//!   appearance. It can still be REGENERATED over, but only
//!   under `/NeedAppearances` and only from a safe single-line
//!   WinAnsi scalar value — multiline/comb-flagged fields
//!   (whose showing or unknown appearance is kept instead),
//!   non-WinAnsi values, and non-scalar `/V` are never
//!   regenerated over. A valued text/dropdown field whose
//!   appearance is unknown and was not so regenerated is kept
//!   as a live widget and reported in
//!   [`FillFormReport::unflattenable`] instead of being baked
//!   (its value cannot be proven shown); every other widget
//!   bakes an unknown appearance as-is.
//!   Signature fields carry no
//!   display value and are detached like pushbuttons. A valued field whose appearance
//!   still cannot be drawn (degenerate `/Rect`, no page, a state
//!   no appearance can be synthesised for, a value with no
//!   WinAnsiEncoding byte, an array/stream `/V`, an appearance
//!   that cannot be judged for a valued text/dropdown field, or a
//!   password field) is kept as a live widget
//!   and reported in [`FillFormReport::unflattenable`] instead of
//!   being silently discarded. Password fields (`/Ff` bit 14) are
//!   always kept + reported on flatten rather than baked, so a
//!   stored password is never printed as readable page text. When
//!   the `/AcroForm` is retained for survivors, `/XFA` and
//!   `/SigFlags` are dropped and `/CO` is filtered to survivors;
//!   when the last signature field is flattened away the catalog
//!   `/Perms` entry is dropped with it (0.4.9).
//!   Multi-line text fields are drawn on one line.
//! - Signature fields cannot be filled (no signing key material here);
//!   attempting to fill one is an [`EditError::UnsupportedField`].

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use lopdf::{Dictionary, Document, Object, ObjectId};
use serde::{Serialize, Serializer};

use crate::{
    add_page_content, add_page_resource, add_stream_object, decode_content_guarded,
    decode_pdf_text, encode_pdf_text, escape_pdf_literal, fmt_num, get_page_resource,
    guard_content_parse, load, rect_from_object, resolve_dict, save, winansi_byte, winansi_bytes,
    ContentDecodeFailure, EditError, MAX_OBJECT_DEPTH,
};

/// Kind of an AcroForm field, as reported by [`list_fields`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FieldType {
    /// `/FT /Tx`
    Text,
    /// `/FT /Btn` without the radio flag.
    Checkbox,
    /// `/FT /Btn` with the radio flag (`/Ff` bit 16).
    Radio,
    /// `/FT /Btn` with the pushbutton flag (`/Ff` bit 17).
    PushButton,
    /// `/FT /Ch`
    Dropdown,
    /// Anything else (e.g. signature), keeping the raw `/FT` name.
    Other(String),
}

impl Serialize for FieldType {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let text = match self {
            FieldType::Text => "text",
            FieldType::Checkbox => "checkbox",
            FieldType::Radio => "radio",
            FieldType::PushButton => "pushbutton",
            FieldType::Dropdown => "dropdown",
            FieldType::Other(raw) => raw.as_str(),
        };
        serializer.serialize_str(text)
    }
}

/// A value supplied to [`fill_form`] for one field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum FieldValue {
    /// Text (or choice string) value.
    Text(String),
    /// Boolean value (checkbox/radio on/off).
    Bool(bool),
}

impl FieldValue {
    /// String form of the value (checkbox booleans render as Yes/Off).
    pub fn as_string(&self) -> String {
        match self {
            FieldValue::Text(text) => text.clone(),
            FieldValue::Bool(true) => "Yes".to_string(),
            FieldValue::Bool(false) => "Off".to_string(),
        }
    }
}

/// One AcroForm field as reported by [`list_fields`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FormField {
    /// Fully-qualified field name (`Parent.Child` for nested fields).
    pub name: String,
    /// Field kind (`text`/`checkbox`/`radio`/`pushbutton`/`dropdown`/other).
    #[serde(rename = "type")]
    pub field_type: FieldType,
    /// Current `/V` value, when present (checkbox/radio export names
    /// such as `Yes`/`Off` are reported verbatim).
    pub value: Option<String>,
    /// 1-based page of the first widget, when the field has one.
    pub page: Option<usize>,
    /// First widget `/Rect` as `[x0, y0, x1, y1]`, when present.
    pub bbox: Option<[f64; 4]>,
}

/// Internal field record with the object ids needed to fill it.
#[derive(Debug, Clone)]
struct FieldInfo {
    name: String,
    field_type: FieldType,
    /// Field dictionary object id (the widget itself for merged fields).
    field_id: ObjectId,
    /// Widget annotation ids (includes `field_id` for merged fields).
    widgets: Vec<ObjectId>,
    /// Inherited/current `/DA` string, when seen on field or widget.
    da: Option<String>,
    /// Resolved (inherited) `/Ff` flags; bit 14 (8192) marks a
    /// password text field (N9).
    flags: i64,
}

/// One PDFDocEncoding byte as a Unicode char (N2, 0.4.8): the
/// 0x80–0x9F repertoire (bullet, daggers, quotes, dashes, ligatures,
/// …) plus 0xA0 = Euro (see `lib.rs` on `encode_pdf_text`). Every
/// other byte maps to itself, matching the Latin-1 approximation in
/// `decode_pdf_text`: ASCII and Latin-1 supplement agree in both
/// encodings. Undefined slots (e.g. 0x9F, 0xAD) keep their byte as a
/// C1/Latin-1 char, which the WinAnsi check then refuses — safe.
fn pdfdoc_char(byte: u8) -> char {
    match byte {
        0x80 => '\u{2022}',
        0x81 => '\u{2020}',
        0x82 => '\u{2021}',
        0x83 => '\u{2026}',
        0x84 => '\u{2014}',
        0x85 => '\u{2013}',
        0x86 => '\u{0192}',
        0x87 => '\u{2044}',
        0x88 => '\u{2039}',
        0x89 => '\u{203A}',
        0x8A => '\u{2212}',
        0x8B => '\u{2030}',
        0x8C => '\u{201E}',
        0x8D => '\u{201C}',
        0x8E => '\u{201D}',
        0x8F => '\u{2018}',
        0x90 => '\u{2019}',
        0x91 => '\u{201A}',
        0x92 => '\u{2122}',
        0x93 => '\u{FB01}',
        0x94 => '\u{FB02}',
        0x95 => '\u{0141}',
        0x96 => '\u{0152}',
        0x97 => '\u{0160}',
        0x98 => '\u{0178}',
        0x99 => '\u{017D}',
        0x9A => '\u{0131}',
        0x9B => '\u{0142}',
        0x9C => '\u{0153}',
        0x9D => '\u{0161}',
        0x9E => '\u{017E}',
        0xA0 => '\u{20AC}',
        _ => byte as char,
    }
}

/// Decode a PDF text string for FIELD values (N2, 0.4.8): UTF-16BE/LE
/// with BOM via `decode_pdf_text`, else PDFDocEncoding via
/// [`pdfdoc_char`]. `decode_pdf_text` alone maps PDFDoc bytes
/// 0x80–0x9F to C1 controls, which no WinAnsi font can draw — a
/// curly quote stored as PDFDoc 0x8D then looked unrepresentable.
/// Local to this file so `lib.rs` stays untouched.
fn decode_field_text(bytes: &[u8]) -> String {
    if bytes.len() >= 2
        && ((bytes[0] == 0xFE && bytes[1] == 0xFF) || (bytes[0] == 0xFF && bytes[1] == 0xFE))
    {
        decode_pdf_text(bytes)
    } else {
        bytes.iter().map(|&b| pdfdoc_char(b)).collect()
    }
}

fn object_text(doc: &Document, obj: &Object) -> Option<String> {
    let resolved;
    let obj = match obj {
        Object::Reference(id) => {
            resolved = doc.get_object(*id).ok()?;
            resolved
        }
        other => other,
    };
    match obj {
        Object::String(bytes, _) => Some(decode_field_text(bytes)),
        Object::Name(name) => Some(String::from_utf8_lossy(name).into_owned()),
        Object::Integer(value) => Some(value.to_string()),
        Object::Boolean(value) => Some(value.to_string()),
        _ => None,
    }
}

fn dict_get_text(doc: &Document, dict: &Dictionary, key: &[u8]) -> Option<String> {
    dict.get(key).ok().and_then(|obj| object_text(doc, obj))
}

/// Whether a decoded field/AP text carries anything worth showing
/// (N2/N7, 0.4.11): any non-whitespace character. This ONE predicate
/// is the value test, the generation test and the `valued &&` gate
/// test combined — whitespace-only text (including Rust-whitespace
/// characters with no WinAnsi byte such as U+3000) is EMPTY for
/// display purposes everywhere, so generation never draws it (as
/// `?` through `winansi_bytes`) and gates never skip it silently.
fn text_has_display_text(text: &str) -> bool {
    text.chars().any(|c| !c.is_whitespace())
}

/// Whether an arbitrary `/V` object carries a value at all (N4):
/// any non-null, non-empty value counts — including arrays (a
/// multi-select list's `/V [(A) (B)]`) and streams (rich text),
/// which [`object_text`] cannot read as a scalar string.
fn object_has_value(doc: &Document, obj: &Object) -> bool {
    HasValueWalk::new().visit(doc, obj, 0)
}

/// Bounded worker for [`object_has_value`] (N1, 0.4.11): a
/// self-referencing `/V` array (`12 0 R` = `[12 0 R 12 0 R]`) made
/// the depth-only recursion visit ~2^128 nodes and hang `flatten`.
/// This walk carries (a) a visited set — a reference already fully
/// evaluated and found valueless is not re-expanded, and a reference
/// back into an ACTIVE ancestor is a cycle; and (b) a step budget
/// charged on every visit. Both a cycle and budget exhaustion are
/// UNPROVABLE and count as VALUED, so the field is kept + reported
/// rather than silently dropped. Direct array nesting stays under
/// the depth cap, which also reads as valued when exceeded.
struct HasValueWalk {
    active: HashSet<ObjectId>,
    done: HashSet<ObjectId>,
    steps_left: usize,
    steps_used: usize,
}

const MAX_HAS_VALUE_STEPS: usize = 256;

impl HasValueWalk {
    fn new() -> Self {
        Self {
            active: HashSet::new(),
            done: HashSet::new(),
            steps_left: MAX_HAS_VALUE_STEPS,
            steps_used: 0,
        }
    }

    fn visit(&mut self, doc: &Document, obj: &Object, depth: usize) -> bool {
        if depth > MAX_OBJECT_DEPTH || self.steps_left == 0 {
            // Unprovable (too deep / over budget): counts as valued.
            return true;
        }
        self.steps_left -= 1;
        self.steps_used += 1;
        match obj {
            Object::Reference(id) => {
                if self.active.contains(id) {
                    return true; // cycle: unprovable => valued
                }
                if self.done.contains(id) {
                    return false; // already evaluated, found valueless
                }
                let Ok(target) = doc.get_object(*id) else {
                    return false;
                };
                let target = target.clone();
                self.active.insert(*id);
                let result = self.visit_inner(doc, &target, depth);
                self.active.remove(id);
                if !result {
                    self.done.insert(*id);
                }
                result
            }
            other => self.visit_inner(doc, other, depth),
        }
    }

    fn visit_inner(&mut self, doc: &Document, obj: &Object, depth: usize) -> bool {
        match obj {
            Object::Null => false,
            // N4 (0.4.8): judged on the DECODED string — a lone BOM
            // (`<FEFF>`, an empty UTF-16BE string) has raw bytes but
            // shows nothing, so it is not a value.
            // N4 (0.4.10) + N2/N7 (0.4.11): whitespace-only text has
            // no display value (shared `text_has_display_text`), so
            // a whitespace-only field flattens instead of being kept.
            Object::String(bytes, _) => text_has_display_text(&decode_field_text(bytes)),
            Object::Name(name) => !name.is_empty(),
            Object::Array(items) => items.iter().any(|item| self.visit(doc, item, depth + 1)),
            Object::Stream(stream) => !stream.content.is_empty(),
            Object::Dictionary(dict) => !dict.is_empty(),
            Object::Boolean(_) | Object::Integer(_) | Object::Real(_) => true,
            // References are handled in `visit` (visited set/budget).
            Object::Reference(_) => false,
        }
    }
}

/// Whether the field (or an ancestor) carries any non-empty `/V`
/// object, scalar or not (N4).
fn field_has_raw_value(doc: &Document, field_id: ObjectId) -> bool {
    let mut current = Some(field_id);
    let mut steps = 0usize;
    while let Some(id) = current {
        if steps > MAX_OBJECT_DEPTH {
            break;
        }
        steps += 1;
        let Ok(dict) = doc.get_dictionary(id) else {
            break;
        };
        if let Ok(obj) = dict.get(b"V") {
            if object_has_value(doc, obj) {
                return true;
            }
        }
        current = dict.get(b"Parent").and_then(Object::as_reference).ok();
    }
    false
}

/// The `/Kids` entries of a dictionary, resolving an indirect array
/// (P3: an indirect `/Kids` otherwise makes a field look widget-less).
fn dict_kids(doc: &Document, dict: &Dictionary) -> Vec<Object> {
    match dict.get(b"Kids") {
        Ok(Object::Array(items)) => items.clone(),
        Ok(Object::Reference(id)) => match doc.get_object(*id) {
            Ok(Object::Array(items)) => items.clone(),
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

fn dict_get_name(dict: &Dictionary, key: &[u8]) -> Option<Vec<u8>> {
    dict.get(key)
        .ok()
        .and_then(|obj| obj.as_name().ok().map(<[u8]>::to_vec))
}

fn dict_get_i64(doc: &Document, dict: &Dictionary, key: &[u8]) -> Option<i64> {
    let obj = dict.get(key).ok()?;
    match obj {
        Object::Integer(value) => Some(*value),
        Object::Real(value) => Some(*value as i64),
        Object::Reference(id) => match doc.get_object(*id) {
            Ok(Object::Integer(value)) => Some(*value),
            Ok(Object::Real(value)) => Some(*value as i64),
            _ => None,
        },
        _ => None,
    }
}

/// `/Ff` flag bits for `/FT /Btn` fields: bit 16 (1-based) is Radio,
/// bit 17 is PushButton.
const FF_RADIO: i64 = 1 << 15;
const FF_PUSHBUTTON: i64 = 1 << 16;
/// `/Ff` bit 14 (1-based): Password text field (N9).
const FF_PASSWORD: i64 = 1 << 13;
/// `/Ff` bit 13 (1-based): Multiline text field (N5, 0.4.8).
const FF_MULTILINE: i64 = 1 << 12;
/// `/Ff` bit 25 (1-based): Comb text field (N5, 0.4.8).
const FF_COMB: i64 = 1 << 24;

/// Classify a field from its `/FT` name and `/Ff` flags.
fn classify(ft: Option<&[u8]>, flags: i64) -> FieldType {
    match ft {
        Some(b"Tx") => FieldType::Text,
        Some(b"Ch") => FieldType::Dropdown,
        Some(b"Btn") => {
            // PushButton wins over Radio: the flags are mutually
            // exclusive in well-formed files, and a pushbutton carries
            // no persistent on/off state at all (D25).
            if flags & FF_PUSHBUTTON != 0 {
                FieldType::PushButton
            } else if flags & FF_RADIO != 0 {
                FieldType::Radio
            } else {
                FieldType::Checkbox
            }
        }
        Some(other) => FieldType::Other(String::from_utf8_lossy(other).into_owned()),
        None => FieldType::Other(String::new()),
    }
}

/// Widget ids belonging to `field_id`: kid dictionaries with
/// `/Subtype /Widget`, plus the field itself when it is a merged widget.
fn widget_ids_of(doc: &Document, field_id: ObjectId, field_dict: &Dictionary) -> Vec<ObjectId> {
    let mut widgets = Vec::new();
    if dict_get_name(field_dict, b"Subtype").as_deref() == Some(b"Widget".as_slice()) {
        widgets.push(field_id);
    }
    for kid in dict_kids(doc, field_dict) {
        if let Ok(kid_id) = kid.as_reference() {
            if let Ok(kid_dict) = doc.get_dictionary(kid_id) {
                if dict_get_name(kid_dict, b"Subtype").as_deref() == Some(b"Widget".as_slice())
                    && !widgets.contains(&kid_id)
                {
                    widgets.push(kid_id);
                }
            }
        }
    }
    widgets
}

/// Find the 1-based page containing `widget_id` in its `/Annots`, and the
/// widget `/Rect` on that page.
fn widget_page_and_rect(doc: &Document, widget_id: ObjectId) -> (Option<usize>, Option<[f64; 4]>) {
    let rect = doc.get_dictionary(widget_id).ok().and_then(|dict| {
        dict.get(b"Rect")
            .ok()
            .and_then(|obj| rect_from_object(doc, obj))
    });
    for (page_no, page_id) in doc.get_pages() {
        let Ok(page) = doc.get_dictionary(page_id) else {
            continue;
        };
        let Some(annots) = page.get(b"Annots").ok() else {
            continue;
        };
        let resolved;
        let items: &[Object] = match annots {
            Object::Array(items) => items,
            Object::Reference(id) => match doc.get_object(*id) {
                Ok(Object::Array(items)) => {
                    resolved = items.clone();
                    &resolved
                }
                _ => continue,
            },
            _ => continue,
        };
        if items
            .iter()
            .any(|item| item.as_reference().ok() == Some(widget_id))
        {
            return (Some(page_no as usize), rect);
        }
    }
    (None, rect)
}

/// Walk `/Fields` recursively (depth-bounded, cycle-safe), collecting
/// leaf fields. Non-field intermediate nodes contribute their `/T` to
/// the qualified name and their `/FT`/`/Ff`/`/V`/`/DA` as inherited values.
#[allow(clippy::too_many_arguments)]
fn walk_fields(
    doc: &Document,
    node_id: ObjectId,
    prefix: &str,
    inherited_ft: Option<Vec<u8>>,
    inherited_value: Option<String>,
    inherited_da: Option<String>,
    inherited_flags: Option<i64>,
    depth: usize,
    visited: &mut HashSet<ObjectId>,
    out: &mut Vec<FieldInfo>,
) {
    if depth > MAX_OBJECT_DEPTH || !visited.insert(node_id) {
        return;
    }
    let Ok(dict) = doc.get_dictionary(node_id) else {
        return;
    };
    let local_name = dict_get_text(doc, dict, b"T").unwrap_or_default();
    let name = if prefix.is_empty() {
        local_name.clone()
    } else if local_name.is_empty() {
        prefix.to_string()
    } else {
        format!("{prefix}.{local_name}")
    };
    let ft = dict_get_name(dict, b"FT").or(inherited_ft);
    let value = dict_get_text(doc, dict, b"V").or(inherited_value);
    let da = dict_get_text(doc, dict, b"DA").or(inherited_da);
    // /Ff is inheritable (D25): a leaf with no local /Ff takes its
    // ancestors' flags, so a parent radio/pushbutton field classifies
    // its kids correctly instead of defaulting to checkbox.
    let flags = dict_get_i64(doc, dict, b"Ff").or(inherited_flags);

    let widgets = widget_ids_of(doc, node_id, dict);
    let mut subfields = Vec::new();
    for kid in dict_kids(doc, dict) {
        if let Ok(kid_id) = kid.as_reference() {
            if widgets.contains(&kid_id) {
                continue;
            }
            subfields.push(kid_id);
        }
    }
    if subfields.is_empty() {
        if !name.is_empty() || ft.is_some() {
            out.push(FieldInfo {
                name,
                field_type: classify(ft.as_deref(), flags.unwrap_or(0)),
                field_id: node_id,
                widgets,
                da,
                flags: flags.unwrap_or(0),
            });
        }
        return;
    }
    for kid_id in subfields {
        walk_fields(
            doc,
            kid_id,
            &name,
            ft.clone(),
            value.clone(),
            da.clone(),
            flags,
            depth + 1,
            visited,
            out,
        );
    }
}

/// Collect every field in document order.
fn collect_fields(doc: &Document) -> Vec<FieldInfo> {
    let mut out = Vec::new();
    let Ok(catalog) = doc.catalog() else {
        return out;
    };
    let Some(acro_obj) = catalog.get(b"AcroForm").ok().cloned() else {
        return out;
    };
    let Some(acro) = resolve_dict(doc, &acro_obj) else {
        return out;
    };
    let Some(fields_obj) = acro.get(b"Fields").ok().cloned() else {
        return out;
    };
    let field_ids: Vec<ObjectId> = match &fields_obj {
        Object::Array(items) => items.iter().filter_map(|i| i.as_reference().ok()).collect(),
        Object::Reference(id) => match doc.get_object(*id) {
            Ok(Object::Array(items)) => {
                items.iter().filter_map(|i| i.as_reference().ok()).collect()
            }
            _ => Vec::new(),
        },
        _ => Vec::new(),
    };
    let mut visited = HashSet::new();
    for id in field_ids {
        walk_fields(
            doc,
            id,
            "",
            None,
            None,
            None,
            None,
            0,
            &mut visited,
            &mut out,
        );
    }
    out
}

/// Resolve the current `/V` string for a collected field (its own, else
/// inherited from its `/Parent` chain, bounded).
fn field_value(doc: &Document, field_id: ObjectId) -> Option<String> {
    let mut current = Some(field_id);
    let mut steps = 0usize;
    while let Some(id) = current {
        if steps > MAX_OBJECT_DEPTH {
            break;
        }
        steps += 1;
        let Ok(dict) = doc.get_dictionary(id) else {
            break;
        };
        if let Ok(obj) = dict.get(b"V") {
            if let Some(text) = object_text(doc, obj) {
                return Some(text);
            }
        }
        current = dict.get(b"Parent").and_then(Object::as_reference).ok();
    }
    None
}

/// List the AcroForm fields of the PDF at `input`.
///
/// Each entry carries the fully-qualified name, kind
/// (`text`/`checkbox`/`radio`/`pushbutton`/`dropdown`/other), current value, 1-based
/// page of its first widget, and that widget's `/Rect` bbox when known.
///
/// # Limits
///
/// Nested fields are reported under `Parent.Child` names. A document
/// without an AcroForm yields an empty list (not an error).
pub fn list_fields(input: &Path) -> Result<Vec<FormField>, EditError> {
    let doc = load(input)?;
    Ok(collect_fields(&doc)
        .iter()
        .map(|info| {
            let (page, bbox) = info
                .widgets
                .first()
                .map_or((None, None), |w| widget_page_and_rect(&doc, *w));
            FormField {
                name: info.name.clone(),
                field_type: info.field_type.clone(),
                value: field_value(&doc, info.field_id),
                page,
                bbox,
            }
        })
        .collect())
}

/// Parse `/DA` for a font resource name and size (`/Helv 12 Tf`).
fn parse_da(da: &str) -> Option<(Vec<u8>, f64)> {
    let tokens: Vec<&str> = da.split_whitespace().collect();
    for window in tokens.windows(3) {
        if window[2] == "Tf" && window[0].starts_with('/') {
            if let Ok(size) = window[1].parse::<f64>() {
                return Some((window[0].as_bytes()[1..].to_vec(), size));
            }
        }
    }
    None
}

/// Ensure a usable font for a widget appearance: reuse the `/DA` font
/// when it resolves on the widget's page, else register base-14
/// Helvetica. Returns `(resource_name, font_ref_object, font_size)`.
fn ensure_widget_font(
    doc: &mut Document,
    page_id: Option<ObjectId>,
    widget_id: ObjectId,
    da: Option<&str>,
    widget_height: f64,
) -> (Vec<u8>, Object, f64) {
    if let (Some(page_id), Some(da_text)) = (page_id, da) {
        if let Some((name, size)) = parse_da(da_text) {
            if let Some(font_obj) = get_page_resource(doc, page_id, "Font", &name) {
                return (name, font_obj, if size > 0.0 { size } else { 12.0 });
            }
        }
    }
    let _ = widget_id;
    // Create (or reuse) a base-14 Helvetica font object.
    let mut font_dict = Dictionary::new();
    font_dict.set("Type", Object::Name(b"Font".to_vec()));
    font_dict.set("Subtype", Object::Name(b"Type1".to_vec()));
    font_dict.set("BaseFont", Object::Name(b"Helvetica".to_vec()));
    font_dict.set("Encoding", Object::Name(b"WinAnsiEncoding".to_vec()));
    let font_id = doc.add_object(Object::Dictionary(font_dict));
    let name = b"RZPDAHelv".to_vec();
    if let Some(page_id) = page_id {
        add_page_resource(doc, page_id, "Font", &name, Object::Reference(font_id));
    }
    let size = if widget_height > 0.0 {
        (widget_height * 0.7).clamp(4.0, 12.0)
    } else {
        12.0
    };
    (name, Object::Reference(font_id), size)
}

/// The on-state export name for a checkbox/radio widget: the first
/// non-`/Off` key of its existing `/AP /N` appearance dict, else `Yes`.
fn widget_on_state(doc: &Document, widget_id: ObjectId) -> String {
    let Ok(dict) = doc.get_dictionary(widget_id) else {
        return "Yes".to_string();
    };
    let Some(ap) = dict.get(b"AP").ok().and_then(|o| resolve_dict(doc, o)) else {
        return "Yes".to_string();
    };
    let Some(normal) = ap.get(b"N").ok().and_then(|o| resolve_dict(doc, o)) else {
        return "Yes".to_string();
    };
    let mut keys: Vec<String> = normal
        .iter()
        .filter_map(|(key, _)| String::from_utf8(key.to_vec()).ok())
        .filter(|key| key != "Off")
        .collect();
    keys.sort();
    keys.into_iter().next().unwrap_or_else(|| "Yes".to_string())
}

/// Build a text appearance stream for `value` in a `w` x `h` widget.
fn text_appearance(
    doc: &mut Document,
    page_id: Option<ObjectId>,
    widget_id: ObjectId,
    da: Option<&str>,
    rect: [f64; 4],
    value: &str,
) -> ObjectId {
    let width = (rect[2] - rect[0]).max(0.0);
    let height = (rect[3] - rect[1]).max(0.0);
    let (font_name, font_obj, size) = ensure_widget_font(doc, page_id, widget_id, da, height);
    let baseline = ((height - size) / 2.0).max(1.0);
    let mut content = format!(
        "BT /{} {} Tf 0 g 2 {} Td (",
        String::from_utf8_lossy(&font_name),
        fmt_num(size),
        fmt_num(baseline),
    )
    .into_bytes();
    content.extend_from_slice(&escape_pdf_literal(&winansi_bytes(value)));
    content.extend_from_slice(b") Tj ET\n");
    let mut dict = Dictionary::new();
    dict.set("Type", Object::Name(b"XObject".to_vec()));
    dict.set("Subtype", Object::Name(b"Form".to_vec()));
    dict.set(
        "BBox",
        Object::Array(vec![
            Object::Integer(0),
            Object::Integer(0),
            Object::Real(width as f32),
            Object::Real(height as f32),
        ]),
    );
    let mut fonts = Dictionary::new();
    fonts.set(font_name.clone(), font_obj);
    let mut resources = Dictionary::new();
    resources.set("Font", Object::Dictionary(fonts));
    dict.set("Resources", Object::Dictionary(resources));
    add_stream_object(doc, dict, content)
}

/// Build one checkbox/radio appearance state stream (an `X` mark for
/// the on state, empty for `/Off`).
fn button_state_stream(doc: &mut Document, rect: [f64; 4], on: bool) -> ObjectId {
    let width = (rect[2] - rect[0]).max(0.0);
    let height = (rect[3] - rect[1]).max(0.0);
    let content = if on && width > 0.0 && height > 0.0 {
        format!(
            "0 g 1 w {} {} m {} {} l {} {} m {} {} l S\n",
            fmt_num(2.0),
            fmt_num(2.0),
            fmt_num(width - 2.0),
            fmt_num(height - 2.0),
            fmt_num(2.0),
            fmt_num(height - 2.0),
            fmt_num(width - 2.0),
            fmt_num(2.0),
        )
        .into_bytes()
    } else {
        Vec::new()
    };
    let mut dict = Dictionary::new();
    dict.set("Type", Object::Name(b"XObject".to_vec()));
    dict.set("Subtype", Object::Name(b"Form".to_vec()));
    dict.set(
        "BBox",
        Object::Array(vec![
            Object::Integer(0),
            Object::Integer(0),
            Object::Real(width as f32),
            Object::Real(height as f32),
        ]),
    );
    add_stream_object(doc, dict, content)
}

/// Widget rect (defaulting to an empty rect at the origin).
fn widget_rect(doc: &Document, widget_id: ObjectId) -> [f64; 4] {
    doc.get_dictionary(widget_id)
        .ok()
        .and_then(|dict| {
            dict.get(b"Rect")
                .ok()
                .and_then(|obj| rect_from_object(doc, obj))
        })
        .unwrap_or([0.0, 0.0, 0.0, 0.0])
}

// Seam (N12, 0.4.12): how many widget→page lookups this thread has
// made. Each lookup is a page scan, so a flatten over N pages × M
// widgets must stay O(N+M), not O(N·M). Thread-local so parallel
// tests cannot pollute each other's counts.
#[cfg(test)]
thread_local! {
    static WIDGET_PAGE_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn note_widget_page_call() {
    WIDGET_PAGE_CALLS.with(|calls| calls.set(calls.get() + 1));
}

#[cfg(test)]
fn widget_page_calls() -> usize {
    WIDGET_PAGE_CALLS.with(|calls| calls.get())
}

#[cfg(test)]
fn reset_widget_page_calls() {
    WIDGET_PAGE_CALLS.with(|calls| calls.set(0));
}

/// Page id containing `widget_id` (by scanning `/Annots` in the
/// caller-supplied page map).
///
/// N12 (0.4.12): the map is built ONCE by the caller (`doc.get_pages()`
/// walks the whole page tree) instead of once per lookup — and the
/// pre-fix inner loop called `get_pages()` again for every page it
/// passed, discarding the result, which made one lookup quadratic
/// in page count.
fn widget_page_in(
    doc: &Document,
    pages: &BTreeMap<u32, ObjectId>,
    widget_id: ObjectId,
) -> Option<ObjectId> {
    #[cfg(test)]
    note_widget_page_call();
    for page_id in pages.values() {
        let Ok(page) = doc.get_dictionary(*page_id) else {
            continue;
        };
        let Some(annots) = page.get(b"Annots").ok() else {
            continue;
        };
        let resolved;
        let items: &[Object] = match annots {
            Object::Array(items) => items,
            Object::Reference(id) => match doc.get_object(*id) {
                Ok(Object::Array(items)) => {
                    resolved = items.clone();
                    &resolved
                }
                _ => continue,
            },
            _ => continue,
        };
        if items
            .iter()
            .any(|item| item.as_reference().ok() == Some(widget_id))
        {
            return Some(*page_id);
        }
    }
    None
}

/// Apply one field value: set `/V` (+ widget `/AS`) and regenerate the
/// appearance stream(s) for every widget of the field.
///
/// `group_exports`/`group_widget_count` describe the whole same-named
/// field group this field belongs to (N10): every widget on-state of
/// every field sharing the name, and their total widget count. For a
/// one-field group they reduce to this field's own widgets.
fn apply_value(
    doc: &mut Document,
    info: &FieldInfo,
    value: &FieldValue,
    group_exports: &[String],
    group_widget_count: usize,
    generated_appearances: &mut HashSet<ObjectId>,
    pages: &BTreeMap<u32, ObjectId>,
) -> Result<(), EditError> {
    let invalid = |reason: String| EditError::InvalidFieldValue {
        field: info.name.clone(),
        reason,
    };
    match &info.field_type {
        FieldType::Text | FieldType::Dropdown => {
            let text = match value {
                FieldValue::Text(text) => text.clone(),
                FieldValue::Bool(_) => {
                    return Err(invalid(
                        "expected a text/choice string value, got a boolean".to_string(),
                    ));
                }
            };
            if let Ok(dict) = doc.get_dictionary_mut(info.field_id) {
                dict.set("V", encode_pdf_text(&text));
            }
            let display = text.replace(['\n', '\r'], " ");
            let da = info.da.clone();
            for widget_id in &info.widgets {
                let rect = widget_rect(doc, *widget_id);
                let page_id = widget_page_in(doc, pages, *widget_id);
                // N2/N7 (0.4.11): a whitespace-only fill has no
                // display text — install an EMPTY appearance instead
                // of drawing it through `winansi_bytes` (which maps
                // characters like U+3000 to `?`). The `/V` above still
                // stores the verbatim value; it simply shows nothing.
                let ap_id = if text_has_display_text(&display) {
                    text_appearance(doc, page_id, *widget_id, da.as_deref(), rect, &display)
                } else {
                    button_state_stream(doc, rect, false)
                };
                // N1 (0.4.9): record that THIS run generated the
                // appearance (through `winansi_bytes`) so the
                // flatten loop's WinAnsi gate can see it — a
                // non-WinAnsi fill value must be kept + reported,
                // never baked as `?`s.
                generated_appearances.insert(*widget_id);
                if let Ok(dict) = doc.get_dictionary_mut(*widget_id) {
                    let mut ap = Dictionary::new();
                    ap.set("N", Object::Reference(ap_id));
                    dict.set("AP", Object::Dictionary(ap));
                }
            }
            Ok(())
        }
        FieldType::Checkbox | FieldType::Radio => {
            // Each widget owns its export (on-state) name; a radio group
            // must keep them per-widget or every widget's appearance
            // collapses to the first widget's key and `/AS` points at a
            // state most widgets do not have (the selection renders
            // nowhere and flatten drops it).
            let per_widget_on: Vec<String> = info
                .widgets
                .iter()
                .map(|w| widget_on_state(doc, *w))
                .collect();
            let first_on = per_widget_on
                .first()
                .cloned()
                .unwrap_or_else(|| "Yes".to_string());
            // The group's first export: synonyms (and an unambiguous
            // boolean true) select it; non-matching group fields are
            // switched off instead of erroring (N10).
            let group_first = group_exports
                .first()
                .cloned()
                .unwrap_or_else(|| first_on.clone());
            // Accepted values: every on-state in the whole name group
            // (this field's widgets included), plus /Off.
            let mut accepted: Vec<String> = Vec::new();
            for name in group_exports
                .iter()
                .chain(per_widget_on.iter())
                .chain(std::iter::once(&group_first))
            {
                if !accepted.contains(name) {
                    accepted.push(name.clone());
                }
            }
            if !accepted.iter().any(|n| n == "Off") {
                accepted.push("Off".to_string());
            }
            // Distinct real options offered by the whole name group.
            let mut distinct_group_on: Vec<String> = Vec::new();
            for name in group_exports {
                if !distinct_group_on.contains(name) {
                    distinct_group_on.push(name.clone());
                }
            }
            let accepted_list = accepted.join(", ");
            let invalid_export = |given: &str| {
                invalid(format!(
                    "unknown export value '{given}' for this {} field: accepted values are {accepted_list}",
                    if matches!(info.field_type, FieldType::Radio) {
                        "radio"
                    } else {
                        "checkbox"
                    }
                ))
            };
            let state = match value {
                FieldValue::Bool(true) => {
                    // A boolean cannot choose among several real radio
                    // options in the group — the caller must name the
                    // export. Widgets with no /AP all default to the
                    // "Yes" on-state, so distinct_group_on collapses to
                    // one name even though a multi-widget group has
                    // several options to choose between; the group
                    // widget count catches that case too (N10).
                    if matches!(info.field_type, FieldType::Radio)
                        && (distinct_group_on.len() > 1 || group_widget_count > 1)
                    {
                        return Err(invalid(format!(
                            "boolean true is ambiguous for a multi-option radio field: accepted values are {accepted_list}; specify the export name to select"
                        )));
                    }
                    if matches!(info.field_type, FieldType::Radio) {
                        group_first.clone()
                    } else {
                        first_on.clone()
                    }
                }
                FieldValue::Bool(false) => "Off".to_string(),
                FieldValue::Text(text) => {
                    let trimmed = text.trim();
                    // Resolve against the exports of the WHOLE name
                    // group first (N10). Real export names win over
                    // the synonyms: with exports `0`/`1`/`2`, "1"
                    // selects the option named 1 and "0" the option
                    // named 0 — neither is a synonym there.
                    let desired: String =
                        if let Some(on) = group_exports.iter().find(|on| *on == trimmed) {
                            on.clone()
                        } else if let Some(on) = group_exports
                            .iter()
                            .find(|on| on.eq_ignore_ascii_case(trimmed))
                        {
                            // Case-insensitive exact export match (e.g. an
                            // export named `True` for the value `true`)
                            // still wins over the synonyms below.
                            on.clone()
                        } else if trimmed == "Off" {
                            "Off".to_string()
                        } else if trimmed.eq_ignore_ascii_case("true")
                            || trimmed.eq_ignore_ascii_case("yes")
                            || trimmed.eq_ignore_ascii_case("on")
                            || trimmed == "1"
                        {
                            // Synonyms apply only when they are not actual
                            // group export names (checked above).
                            group_first.clone()
                        } else if trimmed.eq_ignore_ascii_case("false")
                            || trimmed.eq_ignore_ascii_case("off")
                            || trimmed == "0"
                            || trimmed.is_empty()
                        {
                            "Off".to_string()
                        } else {
                            return Err(invalid_export(trimmed));
                        };
                    if desired == "Off" {
                        desired
                    } else {
                        // Switch THIS field on only when one of its own
                        // widgets exports the desired value (exact-case
                        // match first, then case-insensitive stored in
                        // this widget's own spelling — exports `a` and
                        // `A` must not collapse to the first (P3)); a
                        // non-matching duplicate field in the group
                        // goes /Off (N10).
                        per_widget_on
                            .iter()
                            .find(|on| *on == &desired)
                            .or_else(|| {
                                per_widget_on
                                    .iter()
                                    .find(|on| on.eq_ignore_ascii_case(&desired))
                            })
                            .cloned()
                            .unwrap_or_else(|| "Off".to_string())
                    }
                }
            };
            if let Ok(dict) = doc.get_dictionary_mut(info.field_id) {
                dict.set("V", Object::Name(state.as_bytes().to_vec()));
            }
            for (idx, widget_id) in info.widgets.iter().enumerate() {
                let on_name = per_widget_on
                    .get(idx)
                    .cloned()
                    .unwrap_or_else(|| first_on.clone());
                let rect = widget_rect(doc, *widget_id);
                let on_id = button_state_stream(doc, rect, true);
                let off_id = button_state_stream(doc, rect, false);
                let mut normal = Dictionary::new();
                normal.set(on_name.as_bytes(), Object::Reference(on_id));
                normal.set(b"Off", Object::Reference(off_id));
                // Per-widget AS: only the widget whose own on-state is the
                // selected value shows its on appearance; others show /Off.
                let widget_as = if state != "Off" && state == on_name {
                    on_name.clone()
                } else {
                    "Off".to_string()
                };
                if let Ok(dict) = doc.get_dictionary_mut(*widget_id) {
                    let mut ap = Dictionary::new();
                    ap.set("N", Object::Dictionary(normal));
                    dict.set("AP", Object::Dictionary(ap));
                    dict.set("AS", Object::Name(widget_as.as_bytes().to_vec()));
                    generated_appearances.insert(*widget_id);
                }
            }
            Ok(())
        }
        FieldType::PushButton => Err(EditError::UnsupportedField {
            field: info.name.clone(),
            reason: "pushbutton field cannot be filled: pushbuttons carry no persistent value"
                .to_string(),
        }),
        FieldType::Other(raw) => {
            let reason = if raw.is_empty() {
                "field type cannot be filled".to_string()
            } else {
                format!("field type '{raw}' cannot be filled")
            };
            Err(EditError::UnsupportedField {
                field: info.name.clone(),
                reason,
            })
        }
    }
}

/// The appearance stream object id to bake for a widget: the `/AS`
/// state of `/AP /N` (or `/N` itself when it is a stream).
fn widget_appearance_stream(doc: &Document, widget_id: ObjectId) -> Option<ObjectId> {
    let dict = doc.get_dictionary(widget_id).ok()?.clone();
    let ap = resolve_dict(doc, dict.get(b"AP").ok()?)?;
    let normal = ap.get(b"N").ok()?.clone();
    match normal {
        Object::Reference(id) => {
            // Could be a stream (text) or a dict-object holding states:
            // only treat references to streams as appearances.
            match doc.get_object(id) {
                Ok(Object::Stream(_)) => Some(id),
                Ok(Object::Dictionary(states)) => {
                    let state_name = dict_get_name(&dict, b"AS")
                        .or_else(|| dict_get_name(&dict, b"V"))
                        .unwrap_or_else(|| b"Off".to_vec());
                    states
                        .get(&state_name)
                        .ok()
                        .and_then(|obj| obj.as_reference().ok())
                }
                _ => None,
            }
        }
        Object::Dictionary(states) => {
            let state_name = dict_get_name(&dict, b"AS")
                .or_else(|| dict_get_name(&dict, b"V"))
                .unwrap_or_else(|| b"Off".to_vec());
            states
                .get(&state_name)
                .ok()
                .and_then(|obj| obj.as_reference().ok())
        }
        _ => None,
    }
}

/// Painting operators in a content stream (N2): text-showing,
/// path fill/stroke, shading, XObject invocation and inline images.
/// A stream using none of these draws nothing, however many bytes
/// it has.
const PAINTING_OPERATORS: &[&str] = &[
    "Tj", "TJ", "'", "\"", "Do", "f", "F", "f*", "B", "B*", "b", "b*", "S", "s", "sh", "BI",
];

/// Whether content-stream bytes invoke any painting operator (N2).
/// Parsed with lopdf so operator-like bytes inside a string literal
/// cannot masquerade as painting; on a decode failure, any
/// non-whitespace byte counts as content (the pre-N2 behaviour).
///
/// N1 (0.4.8): the decode goes through `decode_content_guarded` —
/// a crafted inline image without a colour space panics inside
/// lopdf's parser, and that panic must never reach flatten. Chosen
/// semantics for an undecodable/panicking stream: treat it as
/// drawable (bake the Form XObject as-is, the v0.4.6 behaviour)
/// rather than aborting the whole flatten with a typed error.
fn stream_has_painting_operator(bytes: &[u8]) -> bool {
    match decode_content_guarded(bytes, false) {
        Ok(content) => content
            .operations
            .iter()
            .any(|op| PAINTING_OPERATORS.contains(&op.operator.as_str())),
        Err(_) => bytes.iter().any(|b| !b.is_ascii_whitespace()),
    }
}

/// Whether an operand carries a text string that SHOWS something
/// (N13, 0.4.9): a literal/hex string whose decoded text contains a
/// non-whitespace character, or (for `TJ` arrays) any array element
/// that does. A whitespace-only string (`( ) Tj`) draws no value.
fn operand_string_nonempty(obj: &Object) -> bool {
    match obj {
        Object::String(bytes, _) => text_has_display_text(&decode_field_text(bytes)),
        Object::Array(items) => items.iter().any(operand_string_nonempty),
        _ => false,
    }
}

/// The three outcomes of a "shows a value" judgement (N5, 0.4.11):
/// provably showing, provably empty, or UNKNOWN (undecodable bytes,
/// a content-parse failure/panic, an undecodable nested form, a
/// cycle, or an exhausted step/byte budget). Callers act
/// differently per state: blanking happens ONLY on `Shows`; a valued
/// text field is drawable ONLY on `Shows` (anything else is kept +
/// reported); an unvalued widget bakes its appearance as-is in
/// every state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShowsValue {
    Shows,
    Empty,
    Unknown,
}

/// Shared state for one "shows a value" walk (N2/N14, 0.4.10; N3/
/// N5/N6, 0.4.11; N3/N8, 0.4.13): a STEP budget charged on every
/// XObject visit that is not a memo hit (a missing name is charged
/// before its outcome is decided — a million `/Missing Do` ops
/// cannot bypass it), a DECODED-BYTES budget charged on every form
/// inflation — and on every decode REJECTION, at the budget cap
/// (N3, 0.4.13: a rejected form never reached the charge before,
/// so 256 distinct oversized forms inflated against a budget that
/// never moved) — the set of forms currently being expanded (a
/// `Do` back into an ancestor is a cycle => Unknown), memoised
/// results keyed by (form id, resources context), the set of form
/// ids whose DECODE failed (memoised by form id alone, N3: a
/// decode failure does not depend on the caller's resources, so
/// even a direct-inherited form with no (form, resources) key
/// inflates once per walk), and a count of depth-cap hits (N8: a
/// result whose subtree hit the depth cap is NOT memoised, so a
/// shallow draw of the same form later in the walk can still
/// prove it). The memo is consulted BEFORE the depth cap and
/// BEFORE the spent-budget test, so drawing one memoised tile 300
/// times — or after the last step is spent — costs one step, not
/// 300, and replays its proven result (N6, N8).
struct ShowsValueWalk {
    active: HashSet<ObjectId>,
    done: HashMap<(ObjectId, Option<ObjectId>), ShowsValue>,
    decode_failures: HashSet<ObjectId>,
    depth_cap_hits: usize,
    steps_left: usize,
    steps_used: usize,
    bytes_left: usize,
    /// Seam (N5, 0.4.12): how many nested forms this walk actually
    /// inflated via `stream_bytes_resolved`. Tests assert a repeated
    /// undecodable/oversized form is inflated ONCE per walk, not
    /// once per `Do`.
    form_decodes: usize,
}

const MAX_SHOWS_VALUE_STEPS: usize = 256;
const MAX_SHOWS_VALUE_BYTES: usize = 32 * 1024 * 1024;

impl ShowsValueWalk {
    fn new() -> Self {
        Self {
            active: HashSet::new(),
            done: HashMap::new(),
            decode_failures: HashSet::new(),
            depth_cap_hits: 0,
            steps_left: MAX_SHOWS_VALUE_STEPS,
            steps_used: 0,
            bytes_left: MAX_SHOWS_VALUE_BYTES,
            form_decodes: 0,
        }
    }

    /// Charge one XObject visit against the shared step budget.
    /// Returns false once the budget is exhausted.
    fn charge_step(&mut self) -> bool {
        if self.steps_left == 0 {
            return false;
        }
        self.steps_left -= 1;
        self.steps_used += 1;
        true
    }

    /// Charge decoded content bytes against the shared byte budget.
    /// Returns false when the charge would exceed it — and SPENDS the
    /// budget (`bytes_left := 0`) on that failure (N5, 0.4.12): before
    /// this, a failed charge deducted nothing, so every later form in
    /// the walk inflated again and again against a budget that never
    /// moved. Charging on attempt (before recursing) plus memoised
    /// Unknowns (see `xobject_shows_value`) bounds total inflation:
    /// each distinct form inflates once, and no form inflates at all
    /// once either budget is spent.
    fn charge_bytes(&mut self, n: usize) -> bool {
        if n > self.bytes_left {
            self.bytes_left = 0;
            return false;
        }
        self.bytes_left -= n;
        true
    }

    /// Whether either shared budget is spent. Once spent, the walk
    /// stops expanding `Do`s (no lookups, no inflation); purely
    /// local text-showing operators in already-decoded content may
    /// still prove `Shows` without spending anything.
    fn budget_spent(&self) -> bool {
        self.steps_left == 0 || self.bytes_left == 0
    }
}

/// Whether the XObject named by a `Do` operand SHOWS a value (N13,
/// 0.4.9; three-state since N5, 0.4.11): look into the named
/// form/image in the stream's already-resolved `/XObject` dict
/// (resolved ONCE per stream by the caller and passed by reference
/// — N3: no per-`Do` dictionary clones). A missing XObject shows
/// nothing once its visit has been CHARGED. N14 (0.4.10): a stream
/// with no `/Resources` of its own inherits the enclosing stream's
/// resources (`resources_obj`), as the PDF resource model requires —
/// a nested form drawing through its parent's resources is no longer
/// treated as missing. A cycle or budget exhaustion is `Unknown`
/// (unprovable), never `Shows`.
///
/// Memoisation (N6): keyed by (form id, resources context) — `None`
/// context for a form with its OWN `/Resources` (its result cannot
/// depend on the caller), `Some(resources_id)` for a form inheriting
/// through an indirect resources object. A form inheriting through
/// a DIRECT resources dictionary has no (form, resources) key and
/// its successful result is not memoised (no stable identity) —
/// but the step/byte budgets still bound it, and a DECODE FAILURE
/// is memoised by form id alone (N3, 0.4.13): whether a stream
/// inflates does not depend on the caller's resources, so a
/// direct-inherited rejected form (e.g. ~33 KB of Flate decoding
/// past the 32 MiB cap, drawn 256 times ≈ 8 GiB per walk pre-fix)
/// inflates once. The rejection also CHARGES the byte cap (N3):
/// validation inflates up to the cap before rejecting, and the
/// pre-fix code returned before `charge_bytes`, so 256 DISTINCT
/// rejected forms each inflated against a budget that never
/// moved. `Unknown` results ARE memoised too (N5, 0.4.12): an
/// undecodable or over-budget form replays as `Unknown` for the
/// rest of the walk instead of being re-inflated on every `Do`.
/// Replaying `Unknown` is the safe direction — it can only keep a
/// widget, never blank or drop one — with ONE exception (N8,
/// 0.4.13): a result whose subtree hit the DEPTH CAP is not
/// memoised, because the same form drawn shallowly later in the
/// walk may be provable there (a depth-capped `Unknown` replayed
/// from the memo hid a text-showing form). A cycle result is not
/// memoised only because the active-set check ahead of the charge
/// makes it free anyway. The memo is checked BEFORE the depth
/// cap, before the spent-budget test, and before any charge, so a
/// proven result replays even at depth or after the last step.
fn xobject_shows_value(
    doc: &Document,
    resources_obj: &Object,
    xobjects: Option<&Dictionary>,
    name: &[u8],
    depth: usize,
    walk: &mut ShowsValueWalk,
) -> ShowsValue {
    // N3: every Do visit is charged — including a missing name —
    // before its outcome is decided. The lookup itself is a borrowed
    // hash get on the once-resolved dict, so charging after the
    // (cheap, clone-free) lookup still bounds total work.
    let charged_empty = |walk: &mut ShowsValueWalk| {
        if walk.charge_step() {
            ShowsValue::Empty
        } else {
            ShowsValue::Unknown
        }
    };
    let Some(target) = xobjects.and_then(|dict| dict.get(name).ok()) else {
        return charged_empty(walk);
    };
    let Ok(target_id) = target.as_reference() else {
        return charged_empty(walk);
    };
    // N3 (0.4.13): a form whose decode already failed in this walk
    // replays Unknown by form id alone — free, and independent of
    // the caller's resources and of depth. This is the only memo
    // a direct-inherited form (no stable resources identity) gets.
    if walk.decode_failures.contains(&target_id) {
        return ShowsValue::Unknown;
    }
    let Ok(Object::Stream(inner)) = doc.get_object(target_id) else {
        return charged_empty(walk);
    };
    let is_image = matches!(
        inner.dict.get(b"Subtype"),
        Ok(Object::Name(subtype)) if subtype == b"Image"
    );
    let cache_key: Option<(ObjectId, Option<ObjectId>)> =
        if is_image || inner.dict.get(b"Resources").is_ok() {
            Some((target_id, None))
        } else {
            resources_obj
                .as_reference()
                .ok()
                .map(|rid| (target_id, Some(rid)))
        };
    // N6: memo first — repeated draws of a decided form are free.
    if let Some(key) = cache_key {
        if let Some(cached) = walk.done.get(&key) {
            return *cached;
        }
    }
    // N8 (0.4.13): the depth cap and the spent-budget test come
    // AFTER the memo (above), so a result proven shallowly still
    // replays here. A depth-cap hit is counted, never memoised by
    // the caller frames below, so this form can still be proven
    // by a shallower draw later in the walk.
    if depth > 16 {
        walk.depth_cap_hits += 1;
        return ShowsValue::Unknown;
    }
    if walk.budget_spent() {
        return ShowsValue::Unknown; // budget spent: no lookup-inflation charged
    }
    if walk.active.contains(&target_id) {
        return ShowsValue::Unknown; // cycle: unprovable
    }
    if !walk.charge_step() {
        return ShowsValue::Unknown; // budget exhausted: unprovable
    }
    if is_image {
        if let Some(key) = cache_key {
            walk.done.insert(key, ShowsValue::Shows);
        }
        return ShowsValue::Shows;
    }
    walk.form_decodes += 1;
    let bytes = match stream_bytes_resolved(doc, inner) {
        Ok(bytes) => bytes,
        Err(_) => {
            // N5 (0.4.12) + N3 (0.4.13): memoise the undecodable
            // form by form id alone (resources-independent, so
            // direct-inherited forms are covered too) AND charge
            // the byte cap for the inflation validation already
            // did before rejecting — pre-fix the rejection returned
            // before `charge_bytes`, so the byte budget never moved
            // and every distinct rejected form inflated again.
            walk.decode_failures.insert(target_id);
            walk.charge_bytes(MAX_SHOWS_VALUE_BYTES);
            if let Some(key) = cache_key {
                walk.done.insert(key, ShowsValue::Unknown);
            }
            return ShowsValue::Unknown; // undecodable nested form
        }
    };
    if !walk.charge_bytes(bytes.len()) {
        // N5 (0.4.12): memoise over-budget forms too — the failed
        // charge has already spent the byte budget, and replaying
        // this Unknown keeps later draws inflation-free.
        if let Some(key) = cache_key {
            walk.done.insert(key, ShowsValue::Unknown);
        }
        return ShowsValue::Unknown; // byte budget exhausted
    }
    walk.active.insert(target_id);
    let depth_cap_hits_before = walk.depth_cap_hits;
    let result = stream_has_value_painting_operator_depth(
        doc,
        &inner.dict,
        Some(resources_obj),
        &bytes,
        depth + 1,
        walk,
    );
    walk.active.remove(&target_id);
    if let Some(key) = cache_key {
        // N5 (0.4.12): memoise every result, `Unknown` included —
        // a form whose subtree hit an undecodable form or a spent
        // budget must not be re-expanded on the next draw. N8
        // (0.4.13) exception: a subtree that hit the DEPTH CAP is
        // not memoised — its Unknown is an artefact of this draw's
        // depth, and a shallower draw may prove the form.
        if walk.depth_cap_hits == depth_cap_hits_before {
            walk.done.insert(key, result);
        }
    }
    result
}

/// Whether one operation SHOWS a field value (N3, 0.4.8; N13,
/// 0.4.9; three-state since N5, 0.4.11): a text-showing operator
/// with a non-whitespace string, a `Do` whose named XObject shows a
/// value, or an inline image (`BI`). Decoration-only operations
/// (`re f`, `S`, empty or whitespace-only `Tj`, …) never count.
fn operation_shows_value(
    doc: &Document,
    resources_obj: Option<&Object>,
    xobjects: Option<&Dictionary>,
    op: &lopdf::content::Operation,
    depth: usize,
    walk: &mut ShowsValueWalk,
) -> ShowsValue {
    match op.operator.as_str() {
        "BI" => ShowsValue::Shows,
        "Do" => {
            let Some(name) = op
                .operands
                .first()
                .and_then(|operand| operand.as_name().ok())
            else {
                return ShowsValue::Empty;
            };
            match resources_obj {
                Some(resources) => xobject_shows_value(doc, resources, xobjects, name, depth, walk),
                None => {
                    if walk.charge_step() {
                        ShowsValue::Empty
                    } else {
                        ShowsValue::Unknown
                    }
                }
            }
        }
        "Tj" | "TJ" => {
            if op.operands.first().is_some_and(operand_string_nonempty) {
                ShowsValue::Shows
            } else {
                ShowsValue::Empty
            }
        }
        "'" | "\"" => {
            if op.operands.last().is_some_and(operand_string_nonempty) {
                ShowsValue::Shows
            } else {
                ShowsValue::Empty
            }
        }
        _ => ShowsValue::Empty,
    }
}

/// Whether content-stream bytes show a value, in three states
/// (N5, 0.4.11). `enclosing_resources` is the initial inherited
/// resources object for a stream with no `/Resources` of its own
/// (N12: the page resources for a top-level `/AP`). An undecodable
/// stream (parse failure or guarded panic) is `Unknown` — never
/// judged from its raw bytes.
fn stream_shows_value_state(
    doc: &Document,
    stream_dict: &Dictionary,
    enclosing_resources: Option<&Object>,
    bytes: &[u8],
) -> ShowsValue {
    let mut walk = ShowsValueWalk::new();
    if !walk.charge_bytes(bytes.len()) {
        return ShowsValue::Unknown;
    }
    stream_has_value_painting_operator_depth(
        doc,
        stream_dict,
        enclosing_resources,
        bytes,
        0,
        &mut walk,
    )
}

fn stream_has_value_painting_operator_depth(
    doc: &Document,
    stream_dict: &Dictionary,
    enclosing_resources: Option<&Object>,
    bytes: &[u8],
    depth: usize,
    walk: &mut ShowsValueWalk,
) -> ShowsValue {
    // Resolve this stream's effective resources and /XObject dict
    // ONCE (N3, 0.4.11) and pass them by reference to every `Do` —
    // the pre-fix code cloned both dictionaries per operator.
    let effective_resources: Option<&Object> =
        stream_dict.get(b"Resources").ok().or(enclosing_resources);
    let xobjects_holder: Option<Dictionary> = effective_resources
        .and_then(|obj| resolve_dict(doc, obj))
        .and_then(|resources| resources.get(b"XObject").ok().cloned())
        .and_then(|obj| resolve_dict(doc, &obj));
    match decode_content_guarded(bytes, false) {
        Ok(content) => {
            let mut saw_unknown = false;
            for op in &content.operations {
                // N5 (0.4.12) + N8 (0.4.13): a spent budget stops
                // `Do` EXPANSION, but the test lives in
                // `xobject_shows_value` AFTER its memo check — a
                // memoised result still replays (free) when the
                // budget is spent, and an unmemoised form returns
                // Unknown there without inflating. Local
                // text-showing operators in this already-decoded
                // stream cost no budget and may still prove Shows.
                match operation_shows_value(
                    doc,
                    effective_resources,
                    xobjects_holder.as_ref(),
                    op,
                    depth,
                    walk,
                ) {
                    ShowsValue::Shows => return ShowsValue::Shows,
                    ShowsValue::Unknown => saw_unknown = true,
                    ShowsValue::Empty => {}
                }
            }
            if saw_unknown {
                ShowsValue::Unknown
            } else {
                ShowsValue::Empty
            }
        }
        Err(_) => ShowsValue::Unknown,
    }
}

/// Resolve one `/Filter`-style entry to a direct value for lopdf
/// (N6, 0.4.8): references resolve through arrays elementwise.
/// This mirrors `lib.rs`'s private `stream_with_resolved_filters`
/// helper locally — acroform must resolve indirect filters before
/// judging an appearance, because lopdf's `decompressed_content`
/// silently returns the still-coded bytes for an indirect filter.
///
/// N3 (0.4.10): resolution is bounded in TOTAL work, not just
/// depth. Every node visit (reference follow or array element)
/// charges one shared budget, and a reference back into an object
/// currently being expanded is left unresolved — so a
/// self-referencing filter array (`/Filter 12 0 R`, object 12 an
/// array of 20 references to itself) terminates at once with
/// references left behind, which the caller treats as undecodable,
/// instead of expanding ~20^depth objects.
fn resolve_filter_entry(doc: &Document, obj: &Object) -> Object {
    const MAX_FILTER_RESOLVE_STEPS: usize = 128;
    fn resolve(
        doc: &Document,
        obj: &Object,
        depth: usize,
        active: &mut HashSet<ObjectId>,
        steps_left: &mut usize,
    ) -> Object {
        if depth > 16 || *steps_left == 0 {
            return obj.clone();
        }
        *steps_left -= 1;
        match obj {
            Object::Reference(id) => {
                if active.contains(id) {
                    return obj.clone();
                }
                match doc.get_object(*id) {
                    Ok(target) => {
                        let target = target.clone();
                        active.insert(*id);
                        let resolved = resolve(doc, &target, depth + 1, active, steps_left);
                        active.remove(id);
                        resolved
                    }
                    Err(_) => obj.clone(),
                }
            }
            Object::Array(items) => Object::Array(
                items
                    .iter()
                    .map(|item| resolve(doc, item, depth + 1, active, steps_left))
                    .collect(),
            ),
            other => other.clone(),
        }
    }
    let mut active = HashSet::new();
    let mut steps_left = MAX_FILTER_RESOLVE_STEPS;
    resolve(doc, obj, 0, &mut active, &mut steps_left)
}

/// Whether a predictor `/DecodeParms` dict's row size is invalid
/// against the coded data available (N14, 0.4.9; same rule as
/// `lib.rs`'s `apply_predictor_limited`): checked arithmetic on
/// `colors * bits / 8 * columns`; a row larger than the stream's
/// coded bytes (or overflowing) is rejected BEFORE lopdf sizes row
/// buffers from `/Columns`. Rejection is conservative: the
/// stream counts as undecodable — three-state `Unknown` in the
/// shows-value walk, never judged from its raw coded bytes and
/// never dropped. A valued text/dropdown field is then kept +
/// reported rather than baked; only the unvalued bake path
/// treats an undecodable appearance as drawable and bakes it
/// as-is (N9, 0.4.13). So a highly compressible legitimate
/// predictor stream at worst keeps its widget (valued) or bakes
/// its original Form XObject unchanged (unvalued).
fn predictor_row_invalid(params: &Dictionary, data_len: usize) -> bool {
    let predictor = params
        .get(b"Predictor")
        .and_then(Object::as_i64)
        .unwrap_or(1);
    if !(10..=15).contains(&predictor) {
        return false;
    }
    let columns = params
        .get(b"Columns")
        .and_then(Object::as_i64)
        .unwrap_or(1)
        .max(1);
    let colors = params
        .get(b"Colors")
        .and_then(Object::as_i64)
        .unwrap_or(1)
        .max(1);
    let bits = params
        .get(b"BitsPerComponent")
        .and_then(Object::as_i64)
        .unwrap_or(8)
        .max(8);
    let Some(row_bytes) = colors
        .checked_mul(bits)
        .map(|prod| prod / 8)
        .and_then(|bpp| bpp.checked_mul(columns))
    else {
        return true;
    };
    row_bytes < 0 || (row_bytes as u64) > data_len as u64
}

/// Whether any `/DecodeParms`/`/DP` dict on the (already
/// filter-resolved) stream carries an invalid predictor row (N14).
fn predictor_params_invalid(doc: &Document, resolved: &lopdf::Stream) -> bool {
    for key in [b"DecodeParms".as_slice(), b"DP".as_slice()] {
        let Ok(value) = resolved.dict.get(key).cloned() else {
            continue;
        };
        let mut dicts: Vec<Dictionary> = Vec::new();
        match &value {
            Object::Array(items) => {
                for item in items {
                    if let Some(dict) = resolve_dict(doc, item) {
                        dicts.push(dict);
                    }
                }
            }
            other => {
                if let Some(dict) = resolve_dict(doc, other) {
                    dicts.push(dict);
                }
            }
        }
        if dicts
            .iter()
            .any(|dict| predictor_row_invalid(dict, resolved.content.len()))
        {
            return true;
        }
    }
    false
}

/// Usability check for a first-position Flate stream (N4, 0.4.9;
/// N9, 0.4.10): lopdf's `decompress_zlib` swallows zlib errors and
/// returns partial/empty bytes as `Ok`. A stream that yields NO
/// output at all is undecodable, never "empty". But a stream that
/// inflates to usable output and only then fails — a bad Adler-32
/// checksum is the common case — is judged from that output, as
/// lopdf does: rejecting it would lose the value on the strength
/// of a trailing checksum (N9). Empty coded content stays usable
/// (a genuinely empty stream).
fn first_flate_stream_is_usable(content: &[u8]) -> bool {
    use std::io::Read;
    if content.is_empty() {
        return true;
    }
    const MAX_VALIDATE_BYTES: u64 = 32 * 1024 * 1024;
    let mut decoder = flate2::read::ZlibDecoder::new(content).take(MAX_VALIDATE_BYTES + 1);
    let mut sink = Vec::new();
    match decoder.read_to_end(&mut sink) {
        Ok(_) => (sink.len() as u64) <= MAX_VALIDATE_BYTES,
        // N9: inflation that produced usable output before the
        // error (e.g. bad Adler-32 at the end) is decodable from
        // that output; only a stream yielding nothing is rejected.
        // flate2 may discard the whole output when only the
        // trailing checksum is wrong (single-read streams), so
        // retry as raw deflate — skipping the 2-byte zlib header
        // and ignoring the checksum, exactly lopdf's fallback —
        // accepting only a clean, non-empty raw decode there.
        // Note the first branch above accepts whatever prefix was
        // recovered before the error, even when the deflate data
        // itself is damaged mid-stream, so the judgement then
        // rests on that possibly-truncated prefix (base N8,
        // disclosed unchanged in 0.4.11). Only a stream yielding
        // no usable output at all is undecodable.
        Err(_) => {
            if !sink.is_empty() {
                return (sink.len() as u64) <= MAX_VALIDATE_BYTES;
            }
            if content.len() > 2 {
                let mut raw =
                    flate2::read::DeflateDecoder::new(&content[2..]).take(MAX_VALIDATE_BYTES + 1);
                let mut raw_sink = Vec::new();
                if raw.read_to_end(&mut raw_sink).is_ok() {
                    return !raw_sink.is_empty() && (raw_sink.len() as u64) <= MAX_VALIDATE_BYTES;
                }
            }
            false
        }
    }
}

/// Decompressed bytes of a stream with indirect `/Filter`,
/// `/DecodeParms` and `/DP` entries resolved first (N6, 0.4.8),
/// under the lopdf panic guard (N1). `Err` means undecodable —
/// it must never be judged empty: the shows-value walk treats it
/// as `Unknown` (never blanked; for a valued text/dropdown field
/// the widget is kept + reported rather than baked), while the
/// unvalued bake path treats it as drawable and bakes it as-is.
fn stream_bytes_resolved(
    doc: &Document,
    stream: &lopdf::Stream,
) -> Result<Vec<u8>, ContentDecodeFailure> {
    let mut resolved = stream.clone();
    for key in [
        b"Filter".as_slice(),
        b"DecodeParms".as_slice(),
        b"DP".as_slice(),
    ] {
        if let Ok(value) = stream.dict.get(key) {
            let value = value.clone();
            resolved.dict.set(key, resolve_filter_entry(doc, &value));
        }
    }
    // N14 (0.4.9): validate predictor rows BEFORE lopdf sizes its
    // row buffers from /Columns.
    if predictor_params_invalid(doc, &resolved) {
        return Err(ContentDecodeFailure::Error(lopdf::Error::Syntax(
            "predictor row size exceeds available stream data in appearance stream".to_string(),
        )));
    }
    // N4 (0.4.9): a present-but-unresolvable /Filter (nested/dangling
    // reference lopdf cannot read) must be undecodable, never judged
    // from the raw coded bytes lopdf returns as `Ok`. Likewise a
    // first-position Flate stream that inflates to nothing (N9).
    if stream.dict.get(b"Filter").is_ok() {
        match resolved.filters() {
            Err(source) => return Err(ContentDecodeFailure::Error(source)),
            Ok(filters) => {
                // N10 (0.4.10): an empty filter list means the
                // content is uncompressed — lopdf returns zero
                // bytes here, which would judge a painting
                // appearance empty. Return the raw content (as
                // `lib.rs`'s split path already does).
                if filters.is_empty() {
                    return Ok(resolved.content.clone());
                }
                let first_is_flate =
                    matches!(filters.first(), Some(name) if *name == b"FlateDecode");
                if first_is_flate && !first_flate_stream_is_usable(&resolved.content) {
                    return Err(ContentDecodeFailure::Error(lopdf::Error::Syntax(
                        "appearance stream FlateDecode data does not inflate cleanly".to_string(),
                    )));
                }
            }
        }
    }
    guard_content_parse(|| resolved.decompressed_content())
}

/// Whether the catalog `/AcroForm` asks viewers to regenerate
/// appearances (`/NeedAppearances true`, N2).
fn acroform_need_appearances(doc: &Document) -> bool {
    let Ok(catalog) = doc.catalog() else {
        return false;
    };
    let Some(acro) = catalog
        .get(b"AcroForm")
        .ok()
        .and_then(|obj| resolve_dict(doc, obj))
    else {
        return false;
    };
    match acro.get(b"NeedAppearances") {
        Ok(Object::Boolean(value)) => *value,
        Ok(Object::Reference(id)) => matches!(doc.get_object(*id), Ok(Object::Boolean(true))),
        _ => false,
    }
}

/// Whether an appearance stream carries no drawable content (the
/// same decompressed-or-raw view [`flatten_widget`] bakes from):
/// zero bytes, or bytes invoking no painting operator (N2).
/// Bytes are resolved through [`stream_bytes_resolved`] (N6,
/// 0.4.8): an undecodable stream counts as drawable, never empty.
fn appearance_stream_is_empty(doc: &Document, ap_id: ObjectId) -> bool {
    match doc.get_object(ap_id) {
        Ok(Object::Stream(stream)) => match stream_bytes_resolved(doc, stream) {
            Ok(bytes) => !stream_has_painting_operator(&bytes),
            Err(_) => stream.content.is_empty(),
        },
        _ => true,
    }
}

/// The effective page `/Resources` for `page_id` (N12, 0.4.11;
/// N10, 0.4.12): a top-level `/AP` with no `/Resources` of its own
/// inherits the page's, exactly as renderers resolve it — and
/// `/Resources` is an INHERITABLE page attribute, so when the page
/// dict has none the walk climbs `/Parent` up the page tree
/// (cycle-guarded, depth-capped) until one is found. Pre-0.4.12
/// only the page's own entry was read: a `/Pages`-level resources
/// dict was invisible, the page-level image was judged missing,
/// and `/V` text replaced it (order-dependently, because baking
/// an earlier widget materialised the inherited entry onto the
/// page).
fn page_resources_object(doc: &Document, page_id: ObjectId) -> Option<Object> {
    const MAX_PARENT_DEPTH: usize = 32;
    let mut current = page_id;
    let mut seen: HashSet<ObjectId> = HashSet::new();
    for _ in 0..MAX_PARENT_DEPTH {
        if !seen.insert(current) {
            return None; // /Parent cycle: unprovable, stop
        }
        let dict = doc.get_dictionary(current).ok()?;
        if let Ok(resources) = dict.get(b"Resources") {
            return Some(resources.clone());
        }
        current = dict.get(b"Parent").ok()?.as_reference().ok()?;
    }
    None
}

/// Whether an appearance stream SHOWS a value, in three states
/// (N5, 0.4.11): a text-showing operator with a non-empty string, a
/// showing `Do`, or an inline image — or `Unknown` when the bytes
/// cannot be judged (undecodable stream, nested undecodable form,
/// cycle, exhausted budget). The walk starts with the widget's
/// PAGE resources as the enclosing resources (N12; inherited from
/// the `/Pages` tree when the page has none, N10), so a top-level
/// `/AP` without `/Resources` resolves page-level XObjects.
/// `page_id` is passed in by callers that already know it (N12,
/// 0.4.12) — the walk itself never scans for the widget's page.
fn appearance_stream_shows_value_state(
    doc: &Document,
    ap_id: ObjectId,
    page_id: Option<ObjectId>,
) -> ShowsValue {
    match doc.get_object(ap_id) {
        Ok(Object::Stream(stream)) => match stream_bytes_resolved(doc, stream) {
            Ok(bytes) => {
                let page_resources = page_id.and_then(|p| page_resources_object(doc, p));
                stream_shows_value_state(doc, &stream.dict, page_resources.as_ref(), &bytes)
            }
            Err(_) => ShowsValue::Unknown,
        },
        _ => ShowsValue::Empty,
    }
}

/// Boolean view for USABILITY callers (`ensure_widget_appearance`'s
/// leave-as-is check, the multiline exemption): anything not
/// provably empty — showing OR unknown — counts as a usable
/// existing appearance that must not be regenerated over or
/// blanked. Drawability and blanking use the three-state form
/// instead (N5).
fn appearance_stream_shows_value(
    doc: &Document,
    ap_id: ObjectId,
    page_id: Option<ObjectId>,
) -> bool {
    appearance_stream_shows_value_state(doc, ap_id, page_id) != ShowsValue::Empty
}

/// Whether a widget currently has an appearance [`flatten_widget`]
/// can bake: a resolvable, non-empty appearance stream on a
/// non-degenerate `/Rect`. For a VALUED text/dropdown widget the
/// appearance must also SHOW the value (N3, 0.4.8) — decoration
/// alone does not count; for every other widget any painting
/// operator counts, as before.
fn widget_appearance_is_drawable(
    doc: &Document,
    info: &FieldInfo,
    widget_id: ObjectId,
    page_id: Option<ObjectId>,
) -> bool {
    let Some(ap_id) = widget_appearance_stream(doc, widget_id) else {
        return false;
    };
    let rect = widget_rect(doc, widget_id);
    if !(rect.iter().all(|v| v.is_finite()) && rect[2] > rect[0] && rect[3] > rect[1]) {
        return false;
    }
    if matches!(info.field_type, FieldType::Text | FieldType::Dropdown)
        && widget_has_display_value(doc, info, widget_id)
    {
        // N5 (0.4.11): drawable for a valued text-like widget means
        // PROVABLY showing. An Unknown appearance (undecodable,
        // cyclic, over-budget) is not drawable here — the flatten
        // loop keeps + reports the field instead of baking the
        // appearance and silently dropping the value.
        appearance_stream_shows_value_state(doc, ap_id, page_id) == ShowsValue::Shows
    } else {
        !appearance_stream_is_empty(doc, ap_id)
    }
}

/// Whether the field carries a value that is meant to be SEEN (so
/// losing it on flatten loses content). Pushbuttons carry no
/// persistent value; an unchecked button (`Off`) draws nothing, so
/// its empty `/Off` appearance loses nothing either.
fn field_has_display_value(doc: &Document, info: &FieldInfo) -> bool {
    match &info.field_type {
        // N4 (0.4.8): signature fields are excluded from the
        // display-value test. An invisible signature (`/Rect [0 0 0
        // 0]`, /V a signature dictionary) shows nothing and must not
        // be kept + reported — a surviving signature in a retained
        // /AcroForm would outlive its stripped /SigFlags. Detaching
        // it (v0.4.6 behaviour) is the handling chosen here; a
        // visible signature widget bakes/falls away like a
        // pushbutton (no persistent display value either).
        FieldType::Other(name) if name == "Sig" => false,
        FieldType::Text | FieldType::Dropdown | FieldType::Other(_) => {
            // N4: any non-empty /V object counts, not only scalars
            // object_text can read (arrays, rich-text streams).
            field_has_raw_value(doc, info.field_id)
        }
        FieldType::Checkbox | FieldType::Radio => {
            match field_value(doc, info.field_id) {
                Some(v) => !v.is_empty() && v != "Off",
                // Non-scalar /V (array/stream): object_text saw none.
                None => field_has_raw_value(doc, info.field_id),
            }
        }
        FieldType::PushButton => false,
    }
}

/// Whether this field is a password text field (`/Ff` bit 14, N9).
/// Password values are never baked to page content on flatten.
fn field_is_password(info: &FieldInfo) -> bool {
    matches!(info.field_type, FieldType::Text) && info.flags & FF_PASSWORD != 0
}

/// Whether a text-like field is multiline or comb (N5, 0.4.8): the
/// `/Ff` Multiline (bit 13) or Comb (bit 25) flag, or a scalar value
/// containing a newline. Regenerating such a field's appearance
/// from `/V` (one clipped line, newlines as spaces, unspaced comb
/// text) is strictly worse than its existing appearance, so
/// `/NeedAppearances` must not force it.
fn field_is_multiline_or_comb(doc: &Document, info: &FieldInfo) -> bool {
    if info.flags & FF_MULTILINE != 0 || info.flags & FF_COMB != 0 {
        return true;
    }
    field_value(doc, info.field_id)
        .is_some_and(|value| value.contains('\n') || value.contains('\r'))
}

/// Whether the field's scalar value can be drawn with base-14
/// WinAnsi fonts at all (N3): every character needs a WinAnsi byte.
/// A non-scalar /V (array/stream, N4) has no scalar value to judge
/// here and returns true — the raw-value keep path handles it.
fn field_value_is_winansi_representable(doc: &Document, info: &FieldInfo) -> bool {
    match field_value(doc, info.field_id) {
        Some(value) => value.chars().all(|c| winansi_byte(c).is_some()),
        None => true,
    }
}

/// Whether this is a signature field (N15, 0.4.9).
fn field_is_signature(info: &FieldInfo) -> bool {
    matches!(&info.field_type, FieldType::Other(name) if name == "Sig")
}

/// Whether `/NeedAppearances` regeneration was REFUSED for a valued
/// text-like field (N2, 0.4.9): the flag is set, the field carries a
/// value, but `ensure_widget_appearance` cannot regenerate it — a
/// non-WinAnsi scalar value, or a non-scalar `/V` (array/stream)
/// with no scalar value to draw. The multiline/comb exemption is
/// not a refusal (its good appearance bakes as-is), and an empty
/// scalar is not a refusal either ("draw nothing" / keep the
/// border, N3). Password/hidden widgets are handled by their own
/// gates and excluded here.
fn need_appearances_regeneration_refused(
    doc: &Document,
    info: &FieldInfo,
    widget_id: ObjectId,
    page_id: Option<ObjectId>,
) -> bool {
    if !acroform_need_appearances(doc)
        || !matches!(info.field_type, FieldType::Text | FieldType::Dropdown)
        || field_is_password(info)
        || widget_is_hidden(doc, widget_id)
    {
        return false;
    }
    let shows_value = widget_appearance_stream(doc, widget_id)
        .is_some_and(|ap_id| appearance_stream_shows_value(doc, ap_id, page_id));
    if shows_value
        && field_is_multiline_or_comb(doc, info)
        && field_value(doc, info.field_id).is_some_and(|value| text_has_display_text(&value))
    {
        return false;
    }
    match field_value(doc, info.field_id) {
        Some(value) if text_has_display_text(&value) => {
            !field_value_is_winansi_representable(doc, info)
        }
        Some(_) => false,
        None => field_has_raw_value(doc, info.field_id),
    }
}

/// Replace a widget appearance with an empty (draw-nothing) stream.
/// Returns whether the replacement was installed.
fn blank_widget_appearance(doc: &mut Document, widget_id: ObjectId) -> bool {
    let rect = widget_rect(doc, widget_id);
    let ap_id = button_state_stream(doc, rect, false);
    if let Ok(dict) = doc.get_dictionary_mut(widget_id) {
        let mut ap = Dictionary::new();
        ap.set("N", Object::Reference(ap_id));
        dict.set("AP", Object::Dictionary(ap));
        return true;
    }
    false
}

/// [`field_has_display_value`] refined per widget: a button widget
/// only displays a value when IT is the selected one (its `/AS`, or
/// the field `/V` naming its export for multi-widget groups).
fn widget_has_display_value(doc: &Document, info: &FieldInfo, widget_id: ObjectId) -> bool {
    match &info.field_type {
        FieldType::Checkbox | FieldType::Radio => {
            if let Some(as_name) = doc
                .get_dictionary(widget_id)
                .ok()
                .and_then(|dict| dict_get_name(dict, b"AS"))
            {
                let shown = String::from_utf8_lossy(&as_name).into_owned();
                return !shown.is_empty() && shown != "Off";
            }
            let Some(value) = field_value(doc, info.field_id) else {
                // Non-scalar /V (N4): valued, though no single widget
                // can be named the selected one.
                return field_has_raw_value(doc, info.field_id);
            };
            if value.is_empty() || value == "Off" {
                return false;
            }
            info.widgets.len() == 1 || widget_on_state(doc, widget_id) == value
        }
        _ => field_has_display_value(doc, info),
    }
}

/// Whether a widget annotation is hidden for flatten purposes.
/// Only the Hidden (2) and NoView (32) bits hide a widget. The
/// Invisible bit (1) applies only to non-widget annotation types —
/// a widget carrying `/F 1` is visible in viewers and must bake —
/// and the Print bit (4) says nothing about screen visibility (N16).
fn widget_is_hidden(doc: &Document, widget_id: ObjectId) -> bool {
    let flags = doc
        .get_dictionary(widget_id)
        .ok()
        .and_then(|dict| dict_get_i64(doc, dict, b"F"))
        .unwrap_or(0);
    // Bit 2 Hidden (2), bit 6 NoView (32). Not bit 1 Invisible.
    flags & (2 | 32) != 0
}

/// Parse an appearance stream `/Matrix` (default identity).
fn appearance_matrix(doc: &Document, dict: &Dictionary) -> [f64; 6] {
    let identity = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
    let Some(obj) = dict.get(b"Matrix").ok().cloned() else {
        return identity;
    };
    let resolved;
    let items: &[Object] = match &obj {
        Object::Array(items) => items,
        Object::Reference(id) => match doc.get_object(*id) {
            Ok(Object::Array(items)) => {
                resolved = items.clone();
                &resolved
            }
            _ => return identity,
        },
        _ => return identity,
    };
    if items.len() != 6 {
        return identity;
    }
    let mut out = [0.0f64; 6];
    for (slot, item) in out.iter_mut().zip(items.iter()) {
        match item.as_float() {
            Ok(value) if value.is_finite() => *slot = f64::from(value),
            _ => return identity,
        }
    }
    out
}

/// Generate a missing appearance for a widget that carries a field
/// value, so flattening never silently drops the value with the widget.
/// Widgets that already resolve a drawable appearance stream are left
/// untouched — unless `/NeedAppearances` is true, which forces
/// regeneration from `/V` (N2). An existing but EMPTY (or drawless)
/// appearance stream is treated as missing (D8 residual, N2):
/// `widget_appearance_stream` alone cannot
/// distinguish "draws nothing because the state is /Off" from "draws
/// nothing although the field is valued" — the button arm below keeps
/// the empty `/Off` stream when the displayed state is off.
/// Password fields (N9) and values with no WinAnsi byte (N3) are
/// never regenerated here: the flatten loop keeps them live instead.
/// Returns whether this call generated a new appearance (the
/// flatten loop's WinAnsi gate applies only to generated
/// appearances, N2 0.4.8).
fn ensure_widget_appearance(
    doc: &mut Document,
    info: &FieldInfo,
    widget_id: ObjectId,
    page_id: Option<ObjectId>,
) -> bool {
    if widget_is_hidden(doc, widget_id) {
        return false;
    }
    if field_is_password(info) {
        return false;
    }
    let force_regenerate = acroform_need_appearances(doc);
    let existing_appearance = widget_appearance_stream(doc, widget_id);
    // N12 (0.4.12): compute the three-state judgement ONCE and
    // derive both views from it. Pre-fix this ran the whole walk
    // twice per widget (boolean view + provably-showing twin),
    // each re-inflating the appearance and re-scanning for the
    // widget's page.
    let shown_state =
        existing_appearance.map(|ap_id| appearance_stream_shows_value_state(doc, ap_id, page_id));
    let shows_value = shown_state.is_some_and(|state| state != ShowsValue::Empty);
    // Provably-showing twin for the blanking sites below (N5,
    // 0.4.11; formerly the decodable-only twin of N9): an Unknown
    // appearance counts as showing above (usable as-is), but must
    // never be blanked — blanking acts ONLY on `Shows`.
    let shows_value_proven = shown_state == Some(ShowsValue::Shows);
    let generic_drawable =
        existing_appearance.is_some_and(|ap_id| !appearance_stream_is_empty(doc, ap_id));
    let is_text_like = matches!(info.field_type, FieldType::Text | FieldType::Dropdown);
    if !force_regenerate
        && (if is_text_like {
            shows_value
        } else {
            generic_drawable
        })
    {
        // Existing appearance is usable as-is (N3: for text-like
        // fields "usable" means it actually shows a value, not
        // merely paints decoration).
        return false;
    }
    if force_regenerate
        && is_text_like
        && shows_value
        && field_is_multiline_or_comb(doc, info)
        && field_value(doc, info.field_id).is_some_and(|value| text_has_display_text(&value))
    {
        // N5 (0.4.8): regenerating a multiline/comb appearance from
        // /V (newlines as spaces, one clipped line, unspaced comb
        // text) is strictly worse than the drawable original —
        // keep it even under /NeedAppearances. An EMPTY value is
        // exempt from the exemption: "draw nothing" below replaces
        // the stale appearance instead of baking it.
        return false;
    }
    match &info.field_type {
        FieldType::Text | FieldType::Dropdown => {
            let Some(value) = field_value(doc, info.field_id) else {
                // N2 (0.4.9): no scalar value (absent/null/array/
                // stream /V). Under /NeedAppearances a stale
                // value-showing appearance must be blanked rather
                // than baked; a valued non-scalar field is kept +
                // reported by the flatten loop's refused-
                // regeneration gate. A decoration-only appearance
                // (border/background) is kept as-is (N3).
                // N5 (0.4.10): blank only when the field carries NO
                // raw value at all — an array/stream /V is valued,
                // so its (correct) appearance must survive on the
                // kept widget instead of being erased. N9: never
                // blank an undecodable stream.
                if force_regenerate
                    && shows_value_proven
                    && !field_has_raw_value(doc, info.field_id)
                {
                    return blank_widget_appearance(doc, widget_id);
                }
                return false;
            };
            if !text_has_display_text(&value) {
                // N7/N2 (0.4.11): whitespace-only agrees with empty
                // here (shared `text_has_display_text`) — a `( )` or
                // U+3000 value draws nothing and falls into the same
                // blank-the-stale-AP handling as an empty value,
                // instead of replacing a border with generated
                // whitespace or exempting stale text.
                // N5 (0.4.11): blank ONLY a provably showing AP —
                // an Unknown appearance (undecodable/cyclic/over
                // budget) bakes as-is, never blanked.
                if force_regenerate && shows_value_proven {
                    // N5 (0.4.8) + N3 (0.4.9): under
                    // /NeedAppearances an empty value means "draw
                    // nothing" — replace a stale value-showing
                    // appearance with an empty one rather than
                    // baking the stale text. An appearance that
                    // shows no value (border/background only) is
                    // kept and baked as-is: replacing it would
                    // erase every empty box's frame.
                    return blank_widget_appearance(doc, widget_id);
                }
                return false;
            }
            // N3: winansi_bytes would bake unmappable characters as
            // `?` and discard the real value on flatten — refuse to
            // generate; the caller keeps + reports the field.
            if !field_value_is_winansi_representable(doc, info) {
                return false;
            }
            let display = value.replace(['\n', '\r'], " ");
            let rect = widget_rect(doc, widget_id);
            let ap_id =
                text_appearance(doc, page_id, widget_id, info.da.as_deref(), rect, &display);
            if let Ok(dict) = doc.get_dictionary_mut(widget_id) {
                let mut ap = Dictionary::new();
                ap.set("N", Object::Reference(ap_id));
                dict.set("AP", Object::Dictionary(ap));
                return true;
            }
            false
        }
        FieldType::Checkbox | FieldType::Radio => {
            let as_name = doc
                .get_dictionary(widget_id)
                .ok()
                .and_then(|dict| dict_get_name(dict, b"AS"))
                .map(|name| String::from_utf8_lossy(&name).into_owned());
            // The selected state is knowable from the widget's own /AS,
            // or — for a single-widget button — from the field /V. A
            // multi-widget group without /AP exposes no per-widget
            // export mapping, so nothing is shown rather than guessing.
            let had_as = as_name.is_some();
            let selected = as_name.or_else(|| {
                if info.widgets.len() == 1 {
                    field_value(doc, info.field_id)
                } else {
                    None
                }
            });
            let (on_name, show_on) = match selected.as_deref() {
                Some(name) if name != "Off" && !name.is_empty() => (name.to_string(), true),
                _ => (widget_on_state(doc, widget_id), false),
            };
            // An existing (necessarily empty/drawless, per the guard
            // above) appearance for the /Off display state is correct
            // as-is: regenerating would only replace it with another
            // empty stream. Keep it; the valued/on case falls through.
            // (Under /NeedAppearances the same applies: an /Off widget
            // shows nothing either way.)
            if !show_on && widget_appearance_stream(doc, widget_id).is_some() {
                return false;
            }
            let rect = widget_rect(doc, widget_id);
            let on_id = button_state_stream(doc, rect, true);
            let off_id = button_state_stream(doc, rect, false);
            let mut normal = Dictionary::new();
            normal.set(on_name.as_bytes(), Object::Reference(on_id));
            normal.set(b"Off", Object::Reference(off_id));
            if let Ok(dict) = doc.get_dictionary_mut(widget_id) {
                let mut ap = Dictionary::new();
                ap.set("N", Object::Dictionary(normal));
                dict.set("AP", Object::Dictionary(ap));
                // P3: never invent /AS /Off for a widget that had none.
                // Such a widget may end up kept + reported as
                // unflattenable, and rewriting its /AS would silently
                // switch it off in viewers. Only a widget known to be
                // showing its on-state (or one that already carries
                // /AS) gets an /AS written here.
                if show_on || had_as {
                    let widget_as = if show_on {
                        on_name.clone()
                    } else {
                        "Off".to_string()
                    };
                    dict.set("AS", Object::Name(widget_as.as_bytes().to_vec()));
                }
                return true;
            }
            false
        }
        FieldType::PushButton | FieldType::Other(_) => false,
    }
}

/// Remove a widget from its page's `/Annots` (dropping the entry
/// when it was the last annotation).
fn detach_widget_from_page(doc: &mut Document, widget_id: ObjectId, page_id: ObjectId) {
    if let Ok(page) = doc.get_dictionary(page_id).cloned() {
        if let Ok(annots_obj) = page.get(b"Annots").cloned() {
            let items: Vec<Object> = match &annots_obj {
                Object::Array(items) => items.clone(),
                Object::Reference(id) => match doc.get_object(*id) {
                    Ok(Object::Array(items)) => items.clone(),
                    _ => Vec::new(),
                },
                _ => Vec::new(),
            };
            let kept: Vec<Object> = items
                .into_iter()
                .filter(|item| item.as_reference().ok() != Some(widget_id))
                .collect();
            if let Ok(page_mut) = doc.get_dictionary_mut(page_id) {
                if kept.is_empty() {
                    let _ = page_mut.remove(b"Annots");
                } else {
                    page_mut.set("Annots", Object::Array(kept));
                }
            }
        }
    }
}

/// Bake one widget's appearance into page content and detach the
/// widget annotation. The appearance is always placed as a Form XObject:
/// the stream keeps its own real `/Resources` (read from its `/Resources`
/// entry, never merged into the page), so an AP resource name that
/// collides with a different page resource cannot restyle either side.
/// The placement honours the spec mapping — the appearance's
/// `/Matrix`-transformed `/BBox` is scaled/translated onto the widget
/// `/Rect`. Hidden widgets are the caller's concern: it detaches and
/// reports them without calling this.
///
/// Returns the page-content bytes that draw this widget (the caller
/// concatenates one page's widgets and appends them in a SINGLE
/// stream, so the page is `q`-wrapped once rather than once per widget
/// — N7), or `None` when nothing is baked (no appearance, degenerate
/// rect/content). The widget is detached from `/Annots` only AFTER
/// every `None` check has passed, so a `None` return leaves the
/// widget attached — the caller can keep and report a valued field
/// instead of losing it (D8 residual).
fn flatten_widget(
    doc: &mut Document,
    widget_id: ObjectId,
    page_id: ObjectId,
    counter: &mut u32,
) -> Option<Vec<u8>> {
    let ap_id = widget_appearance_stream(doc, widget_id)?;
    let rect = widget_rect(doc, widget_id);
    let rect_w = rect[2] - rect[0];
    let rect_h = rect[3] - rect[1];
    if rect_w <= 0.0 || rect_h <= 0.0 {
        return None;
    }
    let (decoded_ap, ap_dict) = match doc.get_object(ap_id) {
        Ok(Object::Stream(stream)) => (stream_bytes_resolved(doc, stream), stream.dict.clone()),
        _ => return None,
    };
    // N6 (0.4.8): judge the RESOLVED bytes; an undecodable stream
    // (including one whose indirect filter could not be resolved)
    // is treated as drawable and baked as-is below, never judged
    // from its raw coded bytes.
    if let Ok(bytes) = &decoded_ap {
        if !stream_has_painting_operator(bytes) {
            return None;
        }
    }

    // Spec placement: the form's own /Matrix is applied by the renderer
    // on Do, so the cm supplied here maps the Matrix-transformed /BBox
    // onto the widget /Rect (scale to fit, BBox origin onto Rect origin).
    let parsed_bbox = ap_dict
        .get(b"BBox")
        .ok()
        .and_then(|obj| rect_from_object(doc, obj))
        .filter(|b| b[2] > b[0] && b[3] > b[1] && b.iter().all(|v| v.is_finite()));
    let bbox = parsed_bbox.unwrap_or([0.0, 0.0, rect_w, rect_h]);
    let m = appearance_matrix(doc, &ap_dict);
    let corners = [
        (bbox[0], bbox[1]),
        (bbox[2], bbox[1]),
        (bbox[0], bbox[3]),
        (bbox[2], bbox[3]),
    ]
    .map(|(x, y)| (m[0] * x + m[2] * y + m[4], m[1] * x + m[3] * y + m[5]));
    let bx0 = corners.iter().map(|c| c.0).fold(f64::INFINITY, f64::min);
    let bx1 = corners
        .iter()
        .map(|c| c.0)
        .fold(f64::NEG_INFINITY, f64::max);
    let by0 = corners.iter().map(|c| c.1).fold(f64::INFINITY, f64::min);
    let by1 = corners
        .iter()
        .map(|c| c.1)
        .fold(f64::NEG_INFINITY, f64::max);
    let sx = if bx1 > bx0 && (bx1 - bx0).is_finite() {
        rect_w / (bx1 - bx0)
    } else {
        1.0
    };
    let sy = if by1 > by0 && (by1 - by0).is_finite() {
        rect_h / (by1 - by0)
    } else {
        1.0
    };
    if !sx.is_finite() || !sy.is_finite() || sx <= 0.0 || sy <= 0.0 {
        return None;
    }
    let tx = rect[0] - bx0 * sx;
    let ty = rect[1] - by0 * sy;

    // Every bail-out is behind us: detach now, so a `None` above
    // leaves the widget attached for the caller to keep/report.
    detach_widget_from_page(doc, widget_id, page_id);

    // Normalize the appearance stream dict before `Do` references it as
    // a Form XObject: a bare-dict AP stream (no /Subtype, no /BBox) is
    // dropped by real renderers ("XObject subtype is missing" / "Bad
    // form bounding box") and by razorpdf's own parser. /Resources may
    // stay absent — renderers inherit the page resources then.
    let subtype_is_form = matches!(
        ap_dict.get(b"Subtype"),
        Ok(Object::Name(name)) if name == b"Form"
    );
    if !subtype_is_form || parsed_bbox.is_none() {
        if let Ok(Object::Stream(stream)) = doc.get_object_mut(ap_id) {
            if !subtype_is_form {
                stream.dict.set("Subtype", Object::Name(b"Form".to_vec()));
            }
            if parsed_bbox.is_none() {
                stream.dict.set(
                    "BBox",
                    Object::Array(vec![
                        Object::Integer(0),
                        Object::Integer(0),
                        Object::Real(rect_w as f32),
                        Object::Real(rect_h as f32),
                    ]),
                );
            }
        }
    }

    // Allocate a page XObject name that does not collide with an
    // existing (different) resource on this page.
    let name = loop {
        *counter += 1;
        let candidate = format!("RZPDELFlat{}", *counter);
        match get_page_resource(doc, page_id, "XObject", candidate.as_bytes()) {
            None => break candidate,
            Some(Object::Reference(existing)) if existing == ap_id => break candidate,
            Some(_) => continue,
        }
    };
    add_page_resource(
        doc,
        page_id,
        "XObject",
        name.as_bytes(),
        Object::Reference(ap_id),
    );
    let content = format!(
        "q {} 0 0 {} {} {} cm /{} Do Q\n",
        fmt_num(sx),
        fmt_num(sy),
        fmt_num(tx),
        fmt_num(ty),
        name
    );
    Some(content.into_bytes())
}

/// Drop every field/widget id in `removed_fields`/`removed_widgets`
/// from a `/Fields` (or `/Kids`) id list, recursing into kept nodes
/// and dropping a node whose kids all vanished. Returns the kept ids.
fn clean_field_tree(
    doc: &mut Document,
    ids: Vec<ObjectId>,
    removed_fields: &HashSet<ObjectId>,
    removed_widgets: &HashSet<ObjectId>,
    depth: usize,
    visited: &mut HashSet<ObjectId>,
    dropped: &mut HashSet<ObjectId>,
) -> Vec<ObjectId> {
    let mut kept = Vec::new();
    for id in ids {
        if removed_fields.contains(&id) || removed_widgets.contains(&id) {
            dropped.insert(id);
            continue;
        }
        // N8 (0.4.9): a node dropped on an earlier visit (removed, or
        // all its kids gone) stays dropped — a duplicate `/Fields`
        // entry must not resurrect it via the visited set below.
        if dropped.contains(&id) {
            continue;
        }
        // N15 (0.4.8): a visited set bounds the walk — without it a
        // cyclic /Kids list (e.g. a field listing itself twice)
        // recursed exponentially under the depth cap alone. A
        // back-edge to an already-visited node counts as kept (the
        // node itself is an ancestor being kept), so a self-kid
        // does not drop its own parent.
        if !visited.insert(id) {
            kept.push(id);
            continue;
        }
        let kids: Vec<ObjectId> = doc
            .get_dictionary(id)
            .ok()
            .and_then(|dict| dict.get(b"Kids").ok().cloned())
            .map(|obj| match &obj {
                Object::Array(items) => {
                    items.iter().filter_map(|i| i.as_reference().ok()).collect()
                }
                Object::Reference(kid_list) => match doc.get_object(*kid_list) {
                    Ok(Object::Array(items)) => {
                        items.iter().filter_map(|i| i.as_reference().ok()).collect()
                    }
                    _ => Vec::new(),
                },
                _ => Vec::new(),
            })
            .unwrap_or_default();
        if !kids.is_empty() && depth <= MAX_OBJECT_DEPTH {
            let kept_kids = clean_field_tree(
                doc,
                kids.clone(),
                removed_fields,
                removed_widgets,
                depth + 1,
                visited,
                dropped,
            );
            if kept_kids.is_empty() {
                dropped.insert(id);
                continue;
            }
            if kept_kids.len() != kids.len() {
                if let Ok(dict) = doc.get_dictionary_mut(id) {
                    dict.set(
                        "Kids",
                        Object::Array(
                            kept_kids
                                .iter()
                                .map(|kid| Object::Reference(*kid))
                                .collect(),
                        ),
                    );
                }
            }
        }
        kept.push(id);
    }
    kept
}

/// Rewrite the catalog `/AcroForm /Fields` tree keeping only the
/// fields that were NOT flattened (the unflattenable survivors):
/// fully-flattened fields and baked widgets of surviving fields are
/// removed, so [`list_fields`] on the output shows exactly the kept
/// fields. Used instead of dropping `/AcroForm` when any valued
/// field could not be flattened.
fn retain_unflattened_fields(
    doc: &mut Document,
    removed_fields: &HashSet<ObjectId>,
    removed_widgets: &HashSet<ObjectId>,
) {
    let Ok(catalog_id) = doc.trailer.get(b"Root").and_then(Object::as_reference) else {
        return;
    };
    let Some(acro_obj) = doc
        .get_dictionary(catalog_id)
        .ok()
        .and_then(|catalog| catalog.get(b"AcroForm").ok().cloned())
    else {
        return;
    };
    let Some(acro) = resolve_dict(doc, &acro_obj) else {
        return;
    };
    let top_ids: Vec<ObjectId> = acro
        .get(b"Fields")
        .ok()
        .cloned()
        .map(|obj| match &obj {
            Object::Array(items) => items.iter().filter_map(|i| i.as_reference().ok()).collect(),
            Object::Reference(list_id) => match doc.get_object(*list_id) {
                Ok(Object::Array(items)) => {
                    items.iter().filter_map(|i| i.as_reference().ok()).collect()
                }
                _ => Vec::new(),
            },
            _ => Vec::new(),
        })
        .unwrap_or_default();
    let kept = clean_field_tree(
        doc,
        top_ids,
        removed_fields,
        removed_widgets,
        0,
        &mut HashSet::new(),
        &mut HashSet::new(),
    );
    let fields_array = Object::Array(kept.iter().map(|id| Object::Reference(*id)).collect());
    // N10: the retained AcroForm must not keep the full-form datasets:
    // /XFA carries every field's value (flattened and hidden ones
    // included), /SigFlags advertises a signature workflow that no
    // longer exists, and /CO (calculation order) must name survivors
    // only. Filter /CO against the removed sets before mutating.
    let is_survivor =
        |id: ObjectId| !removed_fields.contains(&id) && !removed_widgets.contains(&id);
    let filtered_co: Option<Vec<Object>> = acro.get(b"CO").ok().map(|obj| {
        let items: Vec<Object> = match obj {
            Object::Array(items) => items.clone(),
            Object::Reference(list_id) => match doc.get_object(*list_id) {
                Ok(Object::Array(items)) => items.clone(),
                _ => Vec::new(),
            },
            _ => Vec::new(),
        };
        items
            .into_iter()
            .filter(|item| item.as_reference().is_ok_and(is_survivor))
            .collect()
    });
    let scrub = |dict: &mut Dictionary| {
        dict.set("Fields", fields_array.clone());
        let _ = dict.remove(b"XFA");
        let _ = dict.remove(b"SigFlags");
        match &filtered_co {
            Some(items) => {
                dict.set("CO", Object::Array(items.clone()));
            }
            None => {
                let _ = dict.remove(b"CO");
            }
        }
    };
    match acro_obj {
        Object::Reference(acro_id) => {
            if let Ok(dict) = doc.get_dictionary_mut(acro_id) {
                scrub(dict);
            }
        }
        Object::Dictionary(_) => {
            if let Ok(catalog) = doc.get_dictionary_mut(catalog_id) {
                if let Ok(Object::Dictionary(acro_dict)) = catalog.get_mut(b"AcroForm") {
                    scrub(acro_dict);
                }
            }
        }
        _ => {}
    }
}

/// What [`fill_form_with_report`] did beyond writing the output.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct FillFormReport {
    /// Fully-qualified names of fields whose widget was skipped as
    /// hidden during flatten (`/F` Hidden or NoView bit; see
    /// [`fill_form_with_report`]). Empty when nothing was skipped or
    /// `flatten` was false.
    pub hidden_skipped: Vec<String>,
    /// Fully-qualified names of VALUED, visible fields that could
    /// not be flattened (no drawable appearance could be generated:
    /// empty `/AP` that regeneration cannot fix, degenerate `/Rect`,
    /// no page, or — for a valued text/dropdown field — an
    /// appearance that cannot be judged: undecodable, cyclic, or
    /// over budget). Their widgets are KEPT as live
    /// form fields in the output (with `/AcroForm` retained for them)
    /// instead of being silently dropped, and the names are reported
    /// here. Empty when nothing was kept or `flatten` was false.
    pub unflattenable: Vec<String>,
}

/// Fill AcroForm fields in `input`, writing `out`.
///
/// `values` maps fully-qualified field names to [`FieldValue`]s. Unknown
/// names are an [`EditError::UnknownFields`] listing every unknown name
/// (never silently ignored, and nothing is written). A value of the
/// wrong kind for a field is an [`EditError::InvalidFieldValue`].
///
/// With `flatten = true`, every widget's appearance is lifted into page
/// content and all widgets (and the `/AcroForm` entry) are removed, so
/// the result is a field-less, text-searchable page. Widgets hidden by
/// the `/F` Hidden or NoView bits are detached without being baked and
/// their field names are reported in
/// [`FillFormReport::hidden_skipped`] instead of being dropped silently
/// (N16). A valued, visible field whose appearance still cannot be
/// drawn after generation is KEPT as a live widget (`/AcroForm` is
/// retained for the kept fields only) and reported in
/// [`FillFormReport::unflattenable`] — never silently discarded
/// (D8 residual). All widgets of a page bake into ONE appended content
/// stream, so each page is `q`-wrapped once no matter how many widgets
/// it carries (N7).
///
/// # Limits
///
/// See the module docs: rich-text and custom-appearance widgets are out
/// of scope; flatten fidelity is verified for simple widgets.
pub fn fill_form_with_report(
    input: &Path,
    out: &Path,
    values: &BTreeMap<String, FieldValue>,
    flatten: bool,
) -> Result<FillFormReport, EditError> {
    let mut doc = load(input)?;
    let fields = collect_fields(&doc);
    let known: HashSet<&str> = fields.iter().map(|f| f.name.as_str()).collect();
    let unknown: Vec<String> = values
        .keys()
        .filter(|name| !known.contains(name.as_str()))
        .cloned()
        .collect();
    if !unknown.is_empty() {
        return Err(EditError::UnknownFields { names: unknown });
    }

    // Group by full field name (D25): distinct field objects may
    // share one name, and a value for that name must fill every one
    // of them — a by-name map keyed on the field would keep only
    // the last and silently leave the others at their old values.
    let mut by_name: BTreeMap<&str, Vec<&FieldInfo>> = BTreeMap::new();
    for info in &fields {
        by_name.entry(info.name.as_str()).or_default().push(info);
    }
    // N1 (0.4.9): widgets whose appearance this run's fill generated
    // (through `winansi_bytes`) — the flatten WinAnsi gate applies
    // to those even though `ensure_widget_appearance` then sees a
    // value-showing appearance and generates nothing itself.
    let mut fill_generated_appearances: HashSet<ObjectId> = HashSet::new();
    // N12 (0.4.12): build the page map ONCE for the whole fill +
    // flatten instead of re-walking the page tree per widget.
    let pages = doc.get_pages();
    for (name, value) in values {
        if let Some(infos) = by_name.get(name.as_str()) {
            // Whole-group exports/widget count (N10), read before any
            // field of this group is mutated: a radio value must
            // validate against every same-named field's exports, and
            // non-matching fields are switched off by `apply_value`.
            let group_exports: Vec<String> = infos
                .iter()
                .flat_map(|info| {
                    info.widgets
                        .iter()
                        .map(|widget_id| widget_on_state(&doc, *widget_id))
                })
                .collect();
            let group_widget_count: usize = infos.iter().map(|info| info.widgets.len()).sum();
            for info in infos {
                apply_value(
                    &mut doc,
                    info,
                    value,
                    &group_exports,
                    group_widget_count,
                    &mut fill_generated_appearances,
                    &pages,
                )?;
            }
        }
    }

    let mut report = FillFormReport::default();
    if flatten {
        // Bake every widget (filled or not) that has an appearance,
        // then drop the whole AcroForm: remaining widget objects
        // become unreachable and are pruned below. Valued, visible
        // widgets that still cannot be drawn are kept live and
        // reported in `unflattenable` instead (D8 residual).
        let mut counter = 0u32;
        let mut widgets: Vec<(ObjectId, ObjectId, usize)> = Vec::new();
        let mut kept_fields: HashSet<ObjectId> = HashSet::new();
        let mut kept_widgets: HashSet<ObjectId> = HashSet::new();
        for (idx, info) in fields.iter().enumerate() {
            if info.widgets.is_empty() {
                // A widget-less, value-only field has no appearance,
                // page, or rect — nothing was ever drawn for it, so
                // flatten removes it with the AcroForm as before
                // (pinned by the CLI wire fixture's widget-less
                // field). The keep-and-report path below is for
                // WIDGETS whose appearance cannot be baked.
                continue;
            }
            for widget_id in &info.widgets {
                match widget_page_in(&doc, &pages, *widget_id) {
                    Some(page_id) => widgets.push((*widget_id, page_id, idx)),
                    None => {
                        if widget_is_hidden(&doc, *widget_id) {
                            // N15 (0.4.9): hidden signatures are
                            // never reported.
                            if !field_is_signature(info)
                                && !report.hidden_skipped.contains(&info.name)
                            {
                                report.hidden_skipped.push(info.name.clone());
                            }
                        } else if widget_has_display_value(&doc, info, *widget_id) {
                            kept_fields.insert(info.field_id);
                            kept_widgets.insert(*widget_id);
                            if !report.unflattenable.contains(&info.name) {
                                report.unflattenable.push(info.name.clone());
                            }
                        }
                    }
                }
            }
        }
        // Collect each page's baked content and append it in ONE stream
        // per page (N7): the page is q-wrapped once by
        // `add_page_content`, not once per widget.
        let mut per_page: Vec<(ObjectId, Vec<u8>)> = Vec::new();
        for (widget_id, page_id, idx) in widgets {
            let info = &fields[idx];
            // Read "valued" BEFORE ensuring an appearance:
            // generation may rewrite a button widget's /AS (the
            // multi-widget no-/AS case sets /Off), which would mask
            // the /V-driven display value the check exists to catch.
            let valued = widget_has_display_value(&doc, info, widget_id);
            // Generate a missing (or empty) appearance first (never
            // drop a valued field), then bake it — hidden widgets are
            // detached without being baked and reported here (N16).
            // `generated_appearance` records whether THIS run created
            // the appearance (N2, 0.4.8): only generated appearances
            // pass through `winansi_bytes`, so only they are subject
            // to the WinAnsi gate below.
            let generated_appearance =
                ensure_widget_appearance(&mut doc, info, widget_id, Some(page_id))
                    || fill_generated_appearances.contains(&widget_id);
            if widget_is_hidden(&doc, widget_id) {
                // N15 (0.4.9): a hidden signature widget is detached
                // silently — never listed in `hidden_skipped`.
                if !field_is_signature(info) && !report.hidden_skipped.contains(&info.name) {
                    report.hidden_skipped.push(info.name.clone());
                }
                detach_widget_from_page(&mut doc, widget_id, page_id);
                continue;
            }
            if valued && !widget_appearance_is_drawable(&doc, info, widget_id, Some(page_id)) {
                // Nothing drawable to bake (degenerate rect, or an
                // empty appearance regeneration cannot fix): keep the
                // widget attached and report the field.
                kept_fields.insert(info.field_id);
                kept_widgets.insert(widget_id);
                if !report.unflattenable.contains(&info.name) {
                    report.unflattenable.push(info.name.clone());
                }
                continue;
            }
            if valued && field_is_password(info) {
                // N9: a password value must never bake as readable
                // page text — keep it live and reported, even when
                // a drawable appearance stream exists to bake.
                kept_fields.insert(info.field_id);
                kept_widgets.insert(widget_id);
                if !report.unflattenable.contains(&info.name) {
                    report.unflattenable.push(info.name.clone());
                }
                continue;
            }
            if valued && need_appearances_regeneration_refused(&doc, info, widget_id, Some(page_id))
            {
                // N2 (0.4.9): under /NeedAppearances a valued field
                // whose regeneration was refused (non-WinAnsi scalar,
                // or a non-scalar /V) must be kept + reported — its
                // stale appearance must never bake unreported.
                kept_fields.insert(info.field_id);
                kept_widgets.insert(widget_id);
                if !report.unflattenable.contains(&info.name) {
                    report.unflattenable.push(info.name.clone());
                }
                continue;
            }
            if valued
                && generated_appearance
                && matches!(info.field_type, FieldType::Text | FieldType::Dropdown)
                && !field_value_is_winansi_representable(&doc, info)
            {
                // N3/N2 (0.4.8): a value with no WinAnsi byte would
                // bake as `?`s discarding the original — but ONLY
                // when this run generated the appearance through
                // `winansi_bytes`. An existing appearance carries
                // its own fonts and never passes through WinAnsi
                // encoding, so a non-WinAnsi value behind a good
                // existing /AP bakes fine; buttons draw no text and
                // are never gated here either.
                kept_fields.insert(info.field_id);
                kept_widgets.insert(widget_id);
                if !report.unflattenable.contains(&info.name) {
                    report.unflattenable.push(info.name.clone());
                }
                // N1 (0.4.9): the kept widget must not keep DISPLAYING
                // the generated `??` appearance (fill generated it
                // through `winansi_bytes` and overwrote any prior
                // /AP). Strip /AP so no `?` stream survives in the
                // output; `prune_objects` below drops the orphan.
                if let Ok(dict) = doc.get_dictionary_mut(widget_id) {
                    let _ = dict.remove(b"AP");
                }
                continue;
            }
            match flatten_widget(&mut doc, widget_id, page_id, &mut counter) {
                Some(content) => match per_page.iter_mut().find(|(id, _)| *id == page_id) {
                    Some((_, bytes)) => bytes.extend_from_slice(&content),
                    None => per_page.push((page_id, content)),
                },
                None if valued => {
                    // Drawable by the check above yet unbakeable
                    // (e.g. placement overflowed): flatten_widget
                    // leaves the widget attached, so keep + report.
                    kept_fields.insert(info.field_id);
                    kept_widgets.insert(widget_id);
                    if !report.unflattenable.contains(&info.name) {
                        report.unflattenable.push(info.name.clone());
                    }
                }
                None => {
                    // Unvalued and undrawable (empty text field,
                    // unchecked /Off): nothing is lost by removing
                    // the widget, as before.
                    detach_widget_from_page(&mut doc, widget_id, page_id);
                }
            }
        }
        for (page_id, content) in per_page {
            add_page_content(&mut doc, page_id, content, false)?;
        }
        // N15 (0.4.9): drop catalog /Perms when the last signature
        // field is flattened away, so no signature dictionary (the
        // /DocMDP reference target) stays reachable through it.
        let has_signature = fields.iter().any(field_is_signature);
        let kept_signature = fields
            .iter()
            .any(|info| field_is_signature(info) && kept_fields.contains(&info.field_id));
        if has_signature && !kept_signature {
            if let Ok(catalog_id) = doc.trailer.get(b"Root").and_then(Object::as_reference) {
                if let Ok(catalog) = doc.get_dictionary_mut(catalog_id) {
                    let _ = catalog.remove(b"Perms");
                }
            }
        }
        if kept_fields.is_empty() {
            if let Ok(catalog_id) = doc.trailer.get(b"Root").and_then(Object::as_reference) {
                if let Ok(catalog) = doc.get_dictionary_mut(catalog_id) {
                    let _ = catalog.remove(b"AcroForm");
                }
            }
        } else {
            // Retain /AcroForm for the survivors only: fully-flattened
            // fields (and baked widgets of surviving fields) leave the
            // field tree; kept widgets stay attached to their pages.
            let removed_fields: HashSet<ObjectId> = fields
                .iter()
                .map(|info| info.field_id)
                .filter(|id| !kept_fields.contains(id))
                .collect();
            let removed_widgets: HashSet<ObjectId> = fields
                .iter()
                .flat_map(|info| info.widgets.iter().copied())
                .filter(|id| !kept_widgets.contains(id))
                .collect();
            retain_unflattened_fields(&mut doc, &removed_fields, &removed_widgets);
        }
        doc.prune_objects();
    }

    save(&mut doc, out)?;
    Ok(report)
}

/// Fill AcroForm fields in `input`, writing `out` (reporting-free
/// form of [`fill_form_with_report`]).
pub fn fill_form(
    input: &Path,
    out: &Path,
    values: &BTreeMap<String, FieldValue>,
    flatten: bool,
) -> Result<(), EditError> {
    fill_form_with_report(input, out, values, flatten)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_path(tag: &str) -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "razorpdf-form-{tag}-{}-{n}.pdf",
            std::process::id()
        ))
    }

    fn rect(x0: f32, y0: f32, x1: f32, y1: f32) -> Object {
        Object::Array(vec![
            Object::Real(x0),
            Object::Real(y0),
            Object::Real(x1),
            Object::Real(y1),
        ])
    }

    fn merged_widget(
        doc: &mut Document,
        ft: &str,
        name: &str,
        value: Object,
        rects: (f32, f32, f32, f32),
        extra: &[(&str, Object)],
    ) -> ObjectId {
        let mut dict = Dictionary::new();
        dict.set("Type", Object::Name(b"Annot".to_vec()));
        dict.set("Subtype", Object::Name(b"Widget".to_vec()));
        dict.set("FT", Object::Name(ft.as_bytes().to_vec()));
        dict.set("T", Object::string_literal(name));
        dict.set("V", value);
        dict.set("Rect", rect(rects.0, rects.1, rects.2, rects.3));
        for (key, val) in extra {
            dict.set(*key, val.clone());
        }
        doc.add_object(Object::Dictionary(dict))
    }

    /// One-page form: text `FullName`, checkbox `Subscribe`, dropdown
    /// `Color` — all merged field/widgets on page 1.
    fn form_fixture(tag: &str) -> PathBuf {
        let mut doc = Document::with_version("1.7");
        let mut font = Dictionary::new();
        font.set("Type", Object::Name(b"Font".to_vec()));
        font.set("Subtype", Object::Name(b"Type1".to_vec()));
        font.set("BaseFont", Object::Name(b"Helvetica".to_vec()));
        let font_id = doc.add_object(Object::Dictionary(font));
        let content_id = crate::add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"BT /F1 11 Tf 72 700 Td (Form page) Tj ET\n".to_vec(),
        );
        let text_id = merged_widget(
            &mut doc,
            "Tx",
            "FullName",
            Object::string_literal(""),
            (72.0, 620.0, 300.0, 640.0),
            &[("DA", Object::string_literal("/Helv 12 Tf 0 g"))],
        );
        let btn_id = merged_widget(
            &mut doc,
            "Btn",
            "Subscribe",
            Object::Name(b"Off".to_vec()),
            (72.0, 590.0, 86.0, 604.0),
            &[("AS", Object::Name(b"Off".to_vec()))],
        );
        let choice_id = merged_widget(
            &mut doc,
            "Ch",
            "Color",
            Object::string_literal("Red"),
            (72.0, 540.0, 220.0, 560.0),
            &[(
                "Opt",
                Object::Array(vec![
                    Object::string_literal("Red"),
                    Object::string_literal("Green"),
                    Object::string_literal("Blue"),
                ]),
            )],
        );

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
        page.set(
            "Annots",
            Object::Array(vec![
                Object::Reference(text_id),
                Object::Reference(btn_id),
                Object::Reference(choice_id),
            ]),
        );
        let page_id = doc.add_object(Object::Dictionary(page));
        if let Ok(Object::Dictionary(pages_dict)) = doc.get_object_mut(pages_id) {
            pages_dict.set("Kids", Object::Array(vec![Object::Reference(page_id)]));
        }

        let mut acro = Dictionary::new();
        acro.set(
            "Fields",
            Object::Array(vec![
                Object::Reference(text_id),
                Object::Reference(btn_id),
                Object::Reference(choice_id),
            ]),
        );
        let mut catalog = Dictionary::new();
        catalog.set("Type", Object::Name(b"Catalog".to_vec()));
        catalog.set("Pages", Object::Reference(pages_id));
        catalog.set("AcroForm", Object::Dictionary(acro));
        let catalog_id = doc.add_object(Object::Dictionary(catalog));
        doc.trailer.set("Root", Object::Reference(catalog_id));

        let path = temp_path(tag);
        doc.save(&path).expect("write form fixture");
        path
    }

    /// Two-widget radio group `Choice` (Choice1/Choice2), one page.
    /// Returns (path, field_id, widget1_id, widget2_id).
    fn radio_form_fixture(tag: &str) -> (PathBuf, ObjectId, ObjectId, ObjectId) {
        let mut doc = Document::with_version("1.7");
        let content_id = crate::add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"BT /F1 11 Tf 72 700 Td (Radio page) Tj ET\n".to_vec(),
        );
        let push_widget = |doc: &mut Document,
                           on: &str,
                           r: (f32, f32, f32, f32),
                           off_id: ObjectId,
                           on_id: ObjectId| {
            let mut dict = Dictionary::new();
            dict.set("Type", Object::Name(b"Annot".to_vec()));
            dict.set("Subtype", Object::Name(b"Widget".to_vec()));
            dict.set("Rect", rect(r.0, r.1, r.2, r.3));
            dict.set("AS", Object::Name(b"Off".to_vec()));
            let mut normal = Dictionary::new();
            normal.set(on.as_bytes(), Object::Reference(on_id));
            normal.set(b"Off", Object::Reference(off_id));
            let mut ap = Dictionary::new();
            ap.set("N", Object::Dictionary(normal));
            dict.set("AP", Object::Dictionary(ap));
            doc.add_object(Object::Dictionary(dict))
        };
        // Placeholder stream for the reused /Off appearance.
        let off_id = crate::add_stream_object(&mut doc, Dictionary::new(), Vec::new());
        let on1_id = crate::add_stream_object(&mut doc, Dictionary::new(), b"mark1\n".to_vec());
        let on2_id = crate::add_stream_object(&mut doc, Dictionary::new(), b"mark2\n".to_vec());
        let w1 = push_widget(
            &mut doc,
            "Choice1",
            (72.0, 590.0, 86.0, 604.0),
            off_id,
            on1_id,
        );
        let w2 = push_widget(
            &mut doc,
            "Choice2",
            (100.0, 590.0, 120.0, 610.0),
            off_id,
            on2_id,
        );

        let mut field = Dictionary::new();
        field.set("FT", Object::Name(b"Btn".to_vec()));
        field.set("Ff", Object::Integer(1 << 15));
        field.set("T", Object::string_literal("Choice"));
        field.set("V", Object::Name(b"Off".to_vec()));
        field.set(
            "Kids",
            Object::Array(vec![Object::Reference(w1), Object::Reference(w2)]),
        );
        let field_id = doc.add_object(Object::Dictionary(field));
        for w in [w1, w2] {
            if let Ok(Object::Dictionary(d)) = doc.get_object_mut(w) {
                d.set("Parent", Object::Reference(field_id));
            }
        }

        let mut pages = Dictionary::new();
        pages.set("Type", Object::Name(b"Pages".to_vec()));
        pages.set("Count", Object::Integer(1));
        let pages_id = doc.add_object(Object::Dictionary(pages));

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
        page.set(
            "Annots",
            Object::Array(vec![Object::Reference(w1), Object::Reference(w2)]),
        );
        let page_id = doc.add_object(Object::Dictionary(page));
        if let Ok(Object::Dictionary(pages_dict)) = doc.get_object_mut(pages_id) {
            pages_dict.set("Kids", Object::Array(vec![Object::Reference(page_id)]));
        }

        let mut acro = Dictionary::new();
        acro.set("Fields", Object::Array(vec![Object::Reference(field_id)]));
        let mut catalog = Dictionary::new();
        catalog.set("Type", Object::Name(b"Catalog".to_vec()));
        catalog.set("Pages", Object::Reference(pages_id));
        catalog.set("AcroForm", Object::Dictionary(acro));
        let catalog_id = doc.add_object(Object::Dictionary(catalog));
        doc.trailer.set("Root", Object::Reference(catalog_id));

        let path = temp_path(tag);
        doc.save(&path).expect("write radio fixture");
        (path, field_id, w1, w2)
    }

    /// Assemble pages/catalog around pre-created widget/field objects and
    /// save. `page_font` optionally registers a page `/Font` entry.
    fn finish_doc(
        doc: &mut Document,
        tag: &str,
        annots: Vec<ObjectId>,
        fields: Vec<ObjectId>,
        content_id: ObjectId,
        page_font: Option<(&[u8], ObjectId)>,
    ) -> PathBuf {
        let mut pages = Dictionary::new();
        pages.set("Type", Object::Name(b"Pages".to_vec()));
        pages.set("Count", Object::Integer(1));
        let pages_id = doc.add_object(Object::Dictionary(pages));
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
        if let Some((name, font_id)) = page_font {
            let mut fonts = Dictionary::new();
            fonts.set(name, Object::Reference(font_id));
            let mut resources = Dictionary::new();
            resources.set("Font", Object::Dictionary(fonts));
            page.set("Resources", Object::Dictionary(resources));
        }
        page.set(
            "Annots",
            Object::Array(
                annots
                    .iter()
                    .map(|id| Object::Reference(*id))
                    .collect::<Vec<_>>(),
            ),
        );
        let page_id = doc.add_object(Object::Dictionary(page));
        if let Ok(Object::Dictionary(pages_dict)) = doc.get_object_mut(pages_id) {
            pages_dict.set("Kids", Object::Array(vec![Object::Reference(page_id)]));
        }
        let mut acro = Dictionary::new();
        acro.set(
            "Fields",
            Object::Array(
                fields
                    .iter()
                    .map(|id| Object::Reference(*id))
                    .collect::<Vec<_>>(),
            ),
        );
        let mut catalog = Dictionary::new();
        catalog.set("Type", Object::Name(b"Catalog".to_vec()));
        catalog.set("Pages", Object::Reference(pages_id));
        catalog.set("AcroForm", Object::Dictionary(acro));
        let catalog_id = doc.add_object(Object::Dictionary(catalog));
        doc.trailer.set("Root", Object::Reference(catalog_id));
        let path = temp_path(tag);
        doc.save(&path).expect("write custom fixture");
        path
    }

    /// Radio group whose real export names are `0`, `1`, `2`.
    /// Returns (path, field_id, widget ids in export order).
    fn numeric_radio_fixture(tag: &str) -> (PathBuf, ObjectId, Vec<ObjectId>) {
        let mut doc = Document::with_version("1.7");
        let content_id = crate::add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"BT /F1 11 Tf 72 700 Td (Numeric radio) Tj ET\n".to_vec(),
        );
        let off_id = crate::add_stream_object(&mut doc, Dictionary::new(), Vec::new());
        let mut widgets = Vec::new();
        for (i, export) in ["0", "1", "2"].iter().enumerate() {
            let on_id = crate::add_stream_object(
                &mut doc,
                Dictionary::new(),
                format!("mark{i}\n").into_bytes(),
            );
            let mut dict = Dictionary::new();
            dict.set("Type", Object::Name(b"Annot".to_vec()));
            dict.set("Subtype", Object::Name(b"Widget".to_vec()));
            dict.set(
                "Rect",
                rect(72.0 + 30.0 * i as f32, 590.0, 92.0 + 30.0 * i as f32, 610.0),
            );
            dict.set("AS", Object::Name(b"Off".to_vec()));
            let mut normal = Dictionary::new();
            normal.set(export.as_bytes(), Object::Reference(on_id));
            normal.set(b"Off", Object::Reference(off_id));
            let mut ap = Dictionary::new();
            ap.set("N", Object::Dictionary(normal));
            dict.set("AP", Object::Dictionary(ap));
            widgets.push(doc.add_object(Object::Dictionary(dict)));
        }
        let mut field = Dictionary::new();
        field.set("FT", Object::Name(b"Btn".to_vec()));
        field.set("Ff", Object::Integer(1 << 15));
        field.set("T", Object::string_literal("NumChoice"));
        field.set("V", Object::Name(b"Off".to_vec()));
        field.set(
            "Kids",
            Object::Array(
                widgets
                    .iter()
                    .map(|id| Object::Reference(*id))
                    .collect::<Vec<_>>(),
            ),
        );
        let field_id = doc.add_object(Object::Dictionary(field));
        for w in &widgets {
            if let Ok(Object::Dictionary(d)) = doc.get_object_mut(*w) {
                d.set("Parent", Object::Reference(field_id));
            }
        }
        let path = finish_doc(
            &mut doc,
            tag,
            widgets.clone(),
            vec![field_id],
            content_id,
            None,
        );
        (path, field_id, widgets)
    }

    fn page_content_bytes(path: &Path) -> Vec<u8> {
        let doc = Document::load(path).expect("reload");
        let page_id = *doc.get_pages().get(&1).expect("page 1");
        let dict = doc.get_dictionary(page_id).expect("page dict").clone();
        let contents = dict.get(b"Contents").expect("contents").clone();
        let mut out = Vec::new();
        match &contents {
            Object::Reference(id) => {
                if let Ok(Object::Stream(s)) = doc.get_object(*id) {
                    out.extend_from_slice(&s.decompressed_content().expect("decompress"));
                }
            }
            Object::Array(items) => {
                for item in items {
                    if let Ok(id) = item.as_reference() {
                        if let Ok(Object::Stream(s)) = doc.get_object(id) {
                            out.extend_from_slice(&s.decompressed_content().expect("decompress"));
                            out.push(b'\n');
                        }
                    }
                }
            }
            _ => {}
        }
        // Flattened appearances are baked as Form XObjects: include their
        // streams so callers assert on the rendered page, not just the
        // page-level operators.
        let resources = crate::page_resources(&doc, page_id);
        if let Ok(xobjects) = resources.get(b"XObject") {
            if let Some(xobjects) = resolve_dict(&doc, xobjects) {
                for (_, value) in xobjects.iter() {
                    if let Ok(id) = value.as_reference() {
                        if let Ok(Object::Stream(s)) = doc.get_object(id) {
                            if let Ok(bytes) = s.decompressed_content() {
                                out.extend_from_slice(&bytes);
                                out.push(b'\n');
                            }
                        }
                    }
                }
            }
        }
        out
    }

    #[test]
    fn list_fields_reports_three_types() {
        let src = form_fixture("list");
        let fields = list_fields(&src).expect("list");
        assert_eq!(fields.len(), 3, "{fields:?}");
        let by_name: BTreeMap<&str, &FormField> =
            fields.iter().map(|f| (f.name.as_str(), f)).collect();
        assert_eq!(
            by_name["FullName"].field_type,
            FieldType::Text,
            "{fields:?}"
        );
        assert_eq!(by_name["Subscribe"].field_type, FieldType::Checkbox);
        assert_eq!(by_name["Color"].field_type, FieldType::Dropdown);
        assert_eq!(by_name["Color"].value.as_deref(), Some("Red"));
        assert_eq!(by_name["FullName"].page, Some(1));
        assert_eq!(by_name["FullName"].bbox, Some([72.0, 620.0, 300.0, 640.0]));
        let _ = std::fs::remove_file(&src);
    }

    #[test]
    fn fill_form_roundtrips_values_including_non_ascii() {
        let src = form_fixture("fill");
        let before_bytes = std::fs::read(&src).expect("read input");
        let out = temp_path("fill-out");
        let mut values = BTreeMap::new();
        values.insert(
            "FullName".to_string(),
            FieldValue::Text("José — Núñez".to_string()),
        );
        values.insert("Subscribe".to_string(), FieldValue::Bool(true));
        values.insert("Color".to_string(), FieldValue::Text("Green".to_string()));
        fill_form(&src, &out, &values, false).expect("fill");
        let fields = list_fields(&out).expect("list filled");
        let by_name: BTreeMap<&str, &FormField> =
            fields.iter().map(|f| (f.name.as_str(), f)).collect();
        assert_eq!(by_name.len(), 3);
        assert_eq!(
            by_name["FullName"].value.as_deref(),
            Some("José — Núñez"),
            "{fields:?}"
        );
        assert_eq!(by_name["Subscribe"].value.as_deref(), Some("Yes"));
        assert_eq!(by_name["Color"].value.as_deref(), Some("Green"));
        // Input file byte-identical.
        assert_eq!(std::fs::read(&src).expect("reread input"), before_bytes);
        for p in [&src, &out] {
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn fill_radio_two_widgets_per_widget_as_and_flatten_bakes_mark() {
        let (src, field_id, w1, w2) = radio_form_fixture("radio2");
        let before_bytes = std::fs::read(&src).expect("read input");
        let out = temp_path("radio2-out");
        let mut values = BTreeMap::new();
        values.insert(
            "Choice".to_string(),
            FieldValue::Text("Choice2".to_string()),
        );
        fill_form(&src, &out, &values, false).expect("fill radio");
        assert_eq!(std::fs::read(&src).expect("reread input"), before_bytes);

        let doc = Document::load(&out).expect("reload filled radio");
        let field = doc.get_dictionary(field_id).expect("field dict");
        assert_eq!(
            dict_get_name(field, b"V").as_deref(),
            Some(b"Choice2".as_slice())
        );
        let widget_state = |doc: &Document, id: ObjectId| {
            let dict = doc.get_dictionary(id).expect("widget dict");
            let as_name = dict_get_name(dict, b"AS").expect("AS");
            let ap = resolve_dict(doc, dict.get(b"AP").expect("AP")).expect("AP dict");
            let normal = resolve_dict(doc, ap.get(b"N").expect("N")).expect("N dict");
            let mut keys: Vec<String> = normal
                .iter()
                .map(|(k, _)| String::from_utf8_lossy(k).into_owned())
                .collect();
            keys.sort();
            (String::from_utf8_lossy(&as_name).into_owned(), keys)
        };
        assert_eq!(
            widget_state(&doc, w1),
            (
                "Off".to_string(),
                vec!["Choice1".to_string(), "Off".to_string()]
            ),
            "widget 1 must keep its own on-state and show /Off"
        );
        assert_eq!(
            widget_state(&doc, w2),
            (
                "Choice2".to_string(),
                vec!["Choice2".to_string(), "Off".to_string()]
            ),
            "widget 2 must carry its own on-state as AS"
        );

        // Flatten: the selected widget's mark (20x20 box -> 18 18) is baked
        // into page content; the unselected widget's 12 12 mark is not.
        let flat = temp_path("radio2-flat");
        fill_form(&src, &flat, &values, true).expect("flatten radio");
        assert_eq!(std::fs::read(&src).expect("reread input"), before_bytes);
        let content = page_content_bytes(&flat);
        assert!(
            content.windows(7).any(|w| w == b"18 18 l"),
            "selected radio mark not baked: {}",
            String::from_utf8_lossy(&content)
        );
        assert!(
            !content.windows(7).any(|w| w == b"12 12 l"),
            "unselected radio mark baked: {}",
            String::from_utf8_lossy(&content)
        );
        for p in [&src, &out, &flat] {
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn fill_radio_unknown_export_errors_naming_field_and_accepted() {
        let (src, _field_id, _w1, _w2) = radio_form_fixture("radio-bad");
        let out = temp_path("radio-bad-out");
        let mut values = BTreeMap::new();
        values.insert("Choice".to_string(), FieldValue::Text("Bogus".to_string()));
        let err = fill_form(&src, &out, &values, false).expect_err("unknown export must fail");
        assert!(
            matches!(err, EditError::InvalidFieldValue { .. }),
            "{err:?}"
        );
        let msg = err.to_string();
        assert!(msg.contains("Choice"), "{msg}");
        assert!(msg.contains("Bogus"), "{msg}");
        assert!(msg.contains("Choice1"), "{msg}");
        assert!(msg.contains("Choice2"), "{msg}");
        assert!(msg.contains("Off"), "{msg}");
        assert!(!out.exists(), "no output on unknown export");
        let _ = std::fs::remove_file(&src);
    }

    #[test]
    fn fill_form_unknown_field_errors_naming_it() {
        let src = form_fixture("unknown");
        let out = temp_path("unknown-out");
        let mut values = BTreeMap::new();
        values.insert("NoSuchField".to_string(), FieldValue::Text("x".to_string()));
        values.insert("FullName".to_string(), FieldValue::Text("Ada".to_string()));
        let err = fill_form(&src, &out, &values, false).expect_err("unknown must fail");
        assert!(matches!(err, EditError::UnknownFields { .. }), "{err:?}");
        assert!(err.to_string().contains("NoSuchField"), "{err}");
        assert!(!out.exists(), "no output on unknown field");
        let _ = std::fs::remove_file(&src);
    }

    #[test]
    fn fill_form_wrong_kind_errors_naming_field() {
        let src = form_fixture("wrongkind");
        let out = temp_path("wrongkind-out");
        let mut values = BTreeMap::new();
        values.insert("FullName".to_string(), FieldValue::Bool(true));
        let err = fill_form(&src, &out, &values, false).expect_err("bool for text must fail");
        assert!(
            matches!(err, EditError::InvalidFieldValue { .. }),
            "{err:?}"
        );
        assert!(err.to_string().contains("FullName"), "{err}");
        let _ = std::fs::remove_file(&src);
    }

    #[test]
    fn flatten_removes_fields_and_bakes_text_into_page_content() {
        let src = form_fixture("flatten");
        let before_bytes = std::fs::read(&src).expect("read input");
        let out = temp_path("flatten-out");
        let mut values = BTreeMap::new();
        values.insert(
            "FullName".to_string(),
            FieldValue::Text("FlattenMe77".to_string()),
        );
        values.insert("Subscribe".to_string(), FieldValue::Bool(true));
        values.insert("Color".to_string(), FieldValue::Text("Blue".to_string()));
        fill_form(&src, &out, &values, true).expect("flatten fill");
        let fields = list_fields(&out).expect("list flattened");
        assert!(fields.is_empty(), "flattened doc keeps fields: {fields:?}");
        let content = page_content_bytes(&out);
        assert!(
            content.windows(11).any(|w| w == b"FlattenMe77"),
            "filled text not in page content: {}",
            String::from_utf8_lossy(&content)
        );
        assert!(
            content.windows(2).any(|w| w == b"Tj"),
            "no Tj in page content: {}",
            String::from_utf8_lossy(&content)
        );
        // The flattened page is still extractable text.
        let bytes = std::fs::read(&out).expect("read flattened");
        let pages = razorpdf_core::extractor::extract_document(&bytes, "flattened.pdf")
            .expect("extract flattened");
        let joined = pages
            .iter()
            .flat_map(|p| p.spans.iter().map(|s| s.text.as_str()))
            .collect::<Vec<_>>()
            .join(" ");
        assert!(joined.contains("FlattenMe77"), "extracted: {joined}");
        assert_eq!(std::fs::read(&src).expect("reread input"), before_bytes);
        for p in [&src, &out] {
            let _ = std::fs::remove_file(p);
        }
    }

    fn widget_as(doc: &Document, widget_id: ObjectId) -> String {
        let dict = doc.get_dictionary(widget_id).expect("widget dict");
        String::from_utf8_lossy(&dict_get_name(dict, b"AS").expect("AS")).into_owned()
    }

    #[test]
    fn fill_numeric_radio_export_names_match_before_synonyms() {
        // D7: "1" is a real export name here, not the boolean synonym for
        // "first option" — it must select the widget exporting `1`.
        let (src, field_id, widgets) = numeric_radio_fixture("numradio1");
        let out = temp_path("numradio1-out");
        let mut values = BTreeMap::new();
        values.insert("NumChoice".to_string(), FieldValue::Text("1".to_string()));
        fill_form(&src, &out, &values, false).expect("fill numeric radio 1");
        let doc = Document::load(&out).expect("reload");
        let field = doc.get_dictionary(field_id).expect("field dict");
        assert_eq!(
            dict_get_name(field, b"V").as_deref(),
            Some(b"1".as_slice()),
            "/V must be the export named 1"
        );
        assert_eq!(widget_as(&doc, widgets[0]), "Off", "export 0 widget");
        assert_eq!(widget_as(&doc, widgets[1]), "1", "export 1 widget selected");
        assert_eq!(widget_as(&doc, widgets[2]), "Off", "export 2 widget");
        for p in [&src, &out] {
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn fill_numeric_radio_zero_selects_option_named_zero_not_off() {
        // D7: "0" is a real export name here, not the boolean synonym for
        // Off — it must select the widget exporting `0`.
        let (src, field_id, widgets) = numeric_radio_fixture("numradio0");
        let out = temp_path("numradio0-out");
        let mut values = BTreeMap::new();
        values.insert("NumChoice".to_string(), FieldValue::Text("0".to_string()));
        fill_form(&src, &out, &values, false).expect("fill numeric radio 0");
        let doc = Document::load(&out).expect("reload");
        let field = doc.get_dictionary(field_id).expect("field dict");
        assert_eq!(
            dict_get_name(field, b"V").as_deref(),
            Some(b"0".as_slice()),
            "/V must be the export named 0, not Off"
        );
        assert_eq!(widget_as(&doc, widgets[0]), "0", "export 0 widget selected");
        assert_eq!(widget_as(&doc, widgets[1]), "Off", "export 1 widget");
        assert_eq!(widget_as(&doc, widgets[2]), "Off", "export 2 widget");
        for p in [&src, &out] {
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn fill_multi_option_radio_rejects_boolean_true() {
        // D7: `true` cannot pick among several real options.
        let (src, _field_id, _widgets) = numeric_radio_fixture("numradiobool");
        let out = temp_path("numradiobool-out");
        let mut values = BTreeMap::new();
        values.insert("NumChoice".to_string(), FieldValue::Bool(true));
        let err = fill_form(&src, &out, &values, false)
            .expect_err("boolean true on a multi-option radio must fail");
        assert!(
            matches!(err, EditError::InvalidFieldValue { .. }),
            "{err:?}"
        );
        let msg = err.to_string();
        assert!(msg.contains("NumChoice"), "{msg}");
        assert!(msg.contains("boolean"), "{msg}");
        assert!(msg.contains('1'), "{msg}");
        assert!(!out.exists(), "no output on ambiguous boolean");
        // Boolean false (Off) stays unambiguous and is accepted.
        let mut values = BTreeMap::new();
        values.insert("NumChoice".to_string(), FieldValue::Bool(false));
        fill_form(&src, &out, &values, false).expect("boolean false clears radio");
        let fields = list_fields(&out).expect("list");
        assert_eq!(fields[0].value.as_deref(), Some("Off"), "{fields:?}");
        for p in [&src, &out] {
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn flatten_value_without_ap_keeps_visible_content() {
        // D8(a): a field carrying a value but no /AP must not lose its
        // value when flattened — an appearance is generated and baked.
        let mut doc = Document::with_version("1.7");
        let content_id = crate::add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"BT /F1 11 Tf 72 700 Td (PageHead) Tj ET\n".to_vec(),
        );
        let widget_id = merged_widget(
            &mut doc,
            "Tx",
            "Untouched",
            Object::string_literal("KeepMe99"),
            (72.0, 620.0, 300.0, 640.0),
            &[("DA", Object::string_literal("/Helv 12 Tf 0 g"))],
        );
        let src = finish_doc(
            &mut doc,
            "flatnoap",
            vec![widget_id],
            vec![widget_id],
            content_id,
            None,
        );
        let out = temp_path("flatnoap-out");
        fill_form(&src, &out, &BTreeMap::new(), true).expect("flatten no-AP field");
        assert!(
            list_fields(&out).expect("list flattened").is_empty(),
            "fields must be removed"
        );
        let content = page_content_bytes(&out);
        assert!(
            content.windows(8).any(|w| w == b"KeepMe99"),
            "value without /AP vanished on flatten: {}",
            String::from_utf8_lossy(&content)
        );
        for p in [&src, &out] {
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn flatten_value_with_empty_ap_stream_is_regenerated_and_baked() {
        // D8 residual: a valued field whose /AP stream exists but is
        // EMPTY must not vanish on flatten — a fresh appearance is
        // generated from /V and baked like the no-/AP case.
        let mut doc = Document::with_version("1.7");
        let content_id = crate::add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"BT /F1 11 Tf 72 700 Td (PageHead) Tj ET\n".to_vec(),
        );
        let ap_id = crate::add_stream_object(&mut doc, Dictionary::new(), Vec::new());
        let mut ap = Dictionary::new();
        ap.set("N", Object::Reference(ap_id));
        let widget_id = merged_widget(
            &mut doc,
            "Tx",
            "EmptyAP",
            Object::string_literal("KeepMe99"),
            (72.0, 620.0, 300.0, 640.0),
            &[
                ("AP", Object::Dictionary(ap)),
                ("DA", Object::string_literal("/Helv 12 Tf 0 g")),
            ],
        );
        let src = finish_doc(
            &mut doc,
            "flatemptyap",
            vec![widget_id],
            vec![widget_id],
            content_id,
            None,
        );
        let out = temp_path("flatemptyap-out");
        let report = fill_form_with_report(&src, &out, &BTreeMap::new(), true)
            .expect("flatten empty-AP field");
        assert!(
            report.unflattenable.is_empty() && report.hidden_skipped.is_empty(),
            "regenerated field must not be reported: {report:?}"
        );
        assert!(
            list_fields(&out).expect("list flattened").is_empty(),
            "fields must be removed"
        );
        let content = page_content_bytes(&out);
        assert!(
            content.windows(8).any(|w| w == b"KeepMe99"),
            "value with empty /AP vanished on flatten: {}",
            String::from_utf8_lossy(&content)
        );
        for p in [&src, &out] {
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn flatten_checked_value_with_empty_ap_stream_bakes_mark() {
        // D8 residual (button branch): a checked checkbox whose
        // selected /AP state stream is empty must still bake its
        // mark instead of silently flattening to nothing.
        let mut doc = Document::with_version("1.7");
        let content_id = crate::add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"BT /F1 11 Tf 72 700 Td (PageHead) Tj ET\n".to_vec(),
        );
        let yes_id = crate::add_stream_object(&mut doc, Dictionary::new(), Vec::new());
        let off_id = crate::add_stream_object(&mut doc, Dictionary::new(), Vec::new());
        let mut normal = Dictionary::new();
        normal.set(b"Yes", Object::Reference(yes_id));
        normal.set(b"Off", Object::Reference(off_id));
        let mut ap = Dictionary::new();
        ap.set("N", Object::Dictionary(normal));
        let widget_id = merged_widget(
            &mut doc,
            "Btn",
            "Subscribe",
            Object::Name(b"Yes".to_vec()),
            (72.0, 590.0, 86.0, 604.0),
            &[
                ("AP", Object::Dictionary(ap)),
                ("AS", Object::Name(b"Yes".to_vec())),
            ],
        );
        let src = finish_doc(
            &mut doc,
            "flatemptybtn",
            vec![widget_id],
            vec![widget_id],
            content_id,
            None,
        );
        let out = temp_path("flatemptybtn-out");
        fill_form(&src, &out, &BTreeMap::new(), true).expect("flatten empty-AP checkbox");
        assert!(
            list_fields(&out).expect("list flattened").is_empty(),
            "fields must be removed"
        );
        let content = page_content_bytes(&out);
        let as_text = String::from_utf8_lossy(&content);
        assert!(
            as_text.contains(" l ") && as_text.contains(" S"),
            "checked mark from empty /AP was not baked: {as_text}"
        );
        for p in [&src, &out] {
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn flatten_valued_field_with_degenerate_rect_is_kept_not_dropped() {
        // D8 residual (undrawable shape): a valued visible field
        // whose widget rect has zero width cannot be baked at any
        // size — its value must survive flatten as a live field, and
        // an unvalued sibling must still be removed.
        let mut doc = Document::with_version("1.7");
        let content_id = crate::add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"BT /F1 11 Tf 72 700 Td (PageHead) Tj ET\n".to_vec(),
        );
        let degenerate_id = merged_widget(
            &mut doc,
            "Tx",
            "Degenerate",
            Object::string_literal("KeepMe99"),
            (72.0, 620.0, 72.0, 640.0),
            &[("DA", Object::string_literal("/Helv 12 Tf 0 g"))],
        );
        let ap_id = crate::add_stream_object(&mut doc, Dictionary::new(), Vec::new());
        let mut ap = Dictionary::new();
        ap.set("N", Object::Reference(ap_id));
        let empty_id = merged_widget(
            &mut doc,
            "Tx",
            "EmptyValued",
            Object::string_literal(""),
            (72.0, 580.0, 300.0, 600.0),
            &[
                ("AP", Object::Dictionary(ap)),
                ("DA", Object::string_literal("/Helv 12 Tf 0 g")),
            ],
        );
        let src = finish_doc(
            &mut doc,
            "flatdegen",
            vec![degenerate_id, empty_id],
            vec![degenerate_id, empty_id],
            content_id,
            None,
        );
        let out = temp_path("flatdegen-out");
        let report = fill_form_with_report(&src, &out, &BTreeMap::new(), true)
            .expect("flatten degenerate field");
        assert_eq!(
            report.unflattenable,
            vec!["Degenerate".to_string()],
            "undrawable valued field must be reported: {report:?}"
        );
        assert!(
            report.hidden_skipped.is_empty(),
            "unvalued sibling must not be reported hidden: {report:?}"
        );
        let fields = list_fields(&out).expect("list flattened");
        assert_eq!(
            fields.len(),
            1,
            "only the undrawable valued field may remain: {fields:?}"
        );
        assert_eq!(fields[0].name, "Degenerate", "{fields:?}");
        assert_eq!(
            fields[0].value.as_deref(),
            Some("KeepMe99"),
            "valued field value vanished on flatten: {fields:?}"
        );
        for p in [&src, &out] {
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn flatten_widgetless_value_only_field_is_removed_with_acroform() {
        // Contract pin (CLI wire fixture shape): a widget-less,
        // value-only field was never drawn anywhere, so flatten
        // removes it with the AcroForm and does NOT report it as
        // unflattenable — the keep path is for widgets only.
        let mut doc = Document::with_version("1.7");
        let content_id = crate::add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"BT /F1 11 Tf 72 700 Td (PageHead) Tj ET\n".to_vec(),
        );
        let widget_id = merged_widget(
            &mut doc,
            "Tx",
            "Visible",
            Object::string_literal("Seen77"),
            (72.0, 620.0, 300.0, 640.0),
            &[("DA", Object::string_literal("/Helv 12 Tf 0 g"))],
        );
        let mut orphan = Dictionary::new();
        orphan.set("FT", Object::Name(b"Tx".to_vec()));
        orphan.set("T", Object::string_literal("Orphan"));
        orphan.set("V", Object::string_literal("secret"));
        let orphan_id = doc.add_object(Object::Dictionary(orphan));
        let src = finish_doc(
            &mut doc,
            "flatwidgetless",
            vec![widget_id],
            vec![widget_id, orphan_id],
            content_id,
            None,
        );
        let out = temp_path("flatwidgetless-out");
        let report =
            fill_form_with_report(&src, &out, &BTreeMap::new(), true).expect("flatten widgetless");
        assert!(
            report.unflattenable.is_empty() && report.hidden_skipped.is_empty(),
            "widget-less field must not be reported: {report:?}"
        );
        assert!(
            list_fields(&out).expect("list flattened").is_empty(),
            "widget-less field must be removed with the AcroForm"
        );
        for p in [&src, &out] {
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn flatten_colliding_ap_font_keeps_page_and_ap_fonts_usable() {
        // D8(b): the AP uses /F1 (Times) while the page defines /F1 as a
        // different font (Helvetica). Baked as a Form XObject, each keeps
        // its own /F1 binding.
        let mut doc = Document::with_version("1.7");
        let make_font = |doc: &mut Document, base: &[u8]| {
            let mut font = Dictionary::new();
            font.set("Type", Object::Name(b"Font".to_vec()));
            font.set("Subtype", Object::Name(b"Type1".to_vec()));
            font.set("BaseFont", Object::Name(base.to_vec()));
            doc.add_object(Object::Dictionary(font))
        };
        let page_font_id = make_font(&mut doc, b"Helvetica");
        let ap_font_id = make_font(&mut doc, b"Times-Roman");
        let content_id = crate::add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"BT /F1 11 Tf 72 700 Td (PageHead) Tj ET\n".to_vec(),
        );
        let mut ap_dict = Dictionary::new();
        ap_dict.set("Type", Object::Name(b"XObject".to_vec()));
        ap_dict.set("Subtype", Object::Name(b"Form".to_vec()));
        ap_dict.set(
            "BBox",
            Object::Array(vec![
                Object::Integer(0),
                Object::Integer(0),
                Object::Integer(200),
                Object::Integer(20),
            ]),
        );
        let mut ap_fonts = Dictionary::new();
        ap_fonts.set("F1", Object::Reference(ap_font_id));
        let mut ap_resources = Dictionary::new();
        ap_resources.set("Font", Object::Dictionary(ap_fonts));
        ap_dict.set("Resources", Object::Dictionary(ap_resources));
        let ap_id = crate::add_stream_object(
            &mut doc,
            ap_dict,
            b"BT /F1 12 Tf 4 6 Td (FieldInAP) Tj ET\n".to_vec(),
        );
        let mut ap = Dictionary::new();
        ap.set("N", Object::Reference(ap_id));
        let widget_id = merged_widget(
            &mut doc,
            "Tx",
            "Colliding",
            Object::string_literal("FieldInAP"),
            (72.0, 620.0, 272.0, 640.0),
            &[("AP", Object::Dictionary(ap))],
        );
        let src = finish_doc(
            &mut doc,
            "flatcollide",
            vec![widget_id],
            vec![widget_id],
            content_id,
            Some((b"F1", page_font_id)),
        );
        let out = temp_path("flatcollide-out");
        fill_form(&src, &out, &BTreeMap::new(), true).expect("flatten colliding AP");
        let flat = Document::load(&out).expect("reload flattened");
        let page_id = *flat.get_pages().get(&1).expect("page 1");
        // The page's own /F1 binding is untouched.
        let page_font = get_page_resource(&flat, page_id, "Font", b"F1").expect("page /F1");
        assert_eq!(
            page_font,
            Object::Reference(page_font_id),
            "page /F1 must stay the page font"
        );
        // The appearance is baked as a Form XObject whose own /F1 is the
        // AP font, and the page content invokes it with Do.
        let page_content = page_content_bytes(&out);
        let as_text = String::from_utf8_lossy(&page_content).into_owned();
        assert!(
            as_text.contains(" Do"),
            "no Form XObject invocation: {as_text}"
        );
        assert!(as_text.contains("FieldInAP"), "AP text lost: {as_text}");
        assert!(as_text.contains("PageHead"), "page text lost: {as_text}");
        let resources = crate::page_resources(&flat, page_id);
        let xobjects = resolve_dict(&flat, resources.get(b"XObject").expect("page XObjects"))
            .expect("XObject dict");
        let mut found_ap_font = false;
        for (_, value) in xobjects.iter() {
            let Ok(xid) = value.as_reference() else {
                continue;
            };
            if let Ok(Object::Stream(stream)) = flat.get_object(xid) {
                if let Some(res) = stream
                    .dict
                    .get(b"Resources")
                    .ok()
                    .and_then(|obj| resolve_dict(&flat, obj))
                {
                    if let Some(fonts) = res
                        .get(b"Font")
                        .ok()
                        .and_then(|obj| resolve_dict(&flat, obj))
                    {
                        if fonts.get(b"F1").ok() == Some(&Object::Reference(ap_font_id)) {
                            found_ap_font = true;
                        }
                    }
                }
            }
        }
        assert!(
            found_ap_font,
            "baked XObject must keep the AP's own /F1 (Times) binding"
        );
        assert!(
            list_fields(&out).expect("list flattened").is_empty(),
            "fields must be removed"
        );
        for p in [&src, &out] {
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn flatten_hidden_widget_stays_invisible() {
        // D8(c): a hidden widget (annotation /F Hidden bit) must not
        // become visible page content, while a visible sibling is baked.
        let mut doc = Document::with_version("1.7");
        let content_id = crate::add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"BT /F1 11 Tf 72 700 Td (PageHead) Tj ET\n".to_vec(),
        );
        let make_ap = |doc: &mut Document, text: &str| {
            let mut ap_dict = Dictionary::new();
            ap_dict.set("Type", Object::Name(b"XObject".to_vec()));
            ap_dict.set("Subtype", Object::Name(b"Form".to_vec()));
            ap_dict.set(
                "BBox",
                Object::Array(vec![
                    Object::Integer(0),
                    Object::Integer(0),
                    Object::Integer(200),
                    Object::Integer(20),
                ]),
            );
            let ap_id = crate::add_stream_object(
                doc,
                ap_dict,
                format!("BT /Helv 12 Tf 4 6 Td ({text}) Tj ET\n").into_bytes(),
            );
            let mut ap = Dictionary::new();
            ap.set("N", Object::Reference(ap_id));
            Object::Dictionary(ap)
        };
        let hidden_ap = make_ap(&mut doc, "HiddenSecret");
        let hidden_id = merged_widget(
            &mut doc,
            "Tx",
            "HiddenField",
            Object::string_literal("HiddenSecret"),
            (72.0, 620.0, 272.0, 640.0),
            &[
                ("AP", hidden_ap),
                // Annotation Hidden flag (bit 2, value 2).
                ("F", Object::Integer(2)),
            ],
        );
        let visible_ap = make_ap(&mut doc, "VisibleControl");
        let visible_id = merged_widget(
            &mut doc,
            "Tx",
            "VisibleField",
            Object::string_literal("VisibleControl"),
            (72.0, 580.0, 272.0, 600.0),
            &[("AP", visible_ap)],
        );
        let src = finish_doc(
            &mut doc,
            "flathidden",
            vec![hidden_id, visible_id],
            vec![hidden_id, visible_id],
            content_id,
            None,
        );
        let out = temp_path("flathidden-out");
        fill_form(&src, &out, &BTreeMap::new(), true).expect("flatten hidden");
        let content = page_content_bytes(&out);
        let as_text = String::from_utf8_lossy(&content).into_owned();
        assert!(
            as_text.contains("VisibleControl"),
            "visible control field was not baked: {as_text}"
        );
        assert!(
            !as_text.contains("HiddenSecret"),
            "hidden widget became visible on flatten: {as_text}"
        );
        assert!(
            list_fields(&out).expect("list flattened").is_empty(),
            "fields must be removed"
        );
        for p in [&src, &out] {
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn fill_no_ap_two_widget_radio_rejects_boolean_true() {
        // Round-2 blocker 2: two widgets with no /AP default every
        // widget's on-state to "Yes" (widget_on_state), so distinct_on
        // collapses to one name — but Bool(true) would select both
        // widgets. A boolean must be rejected and the caller must name
        // the export.
        let mut doc = Document::with_version("1.7");
        let content_id = crate::add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"BT /F1 11 Tf 72 700 Td (NoAP radio) Tj ET\n".to_vec(),
        );
        let mut widgets = Vec::new();
        for i in 0..2 {
            let mut dict = Dictionary::new();
            dict.set("Type", Object::Name(b"Annot".to_vec()));
            dict.set("Subtype", Object::Name(b"Widget".to_vec()));
            dict.set(
                "Rect",
                rect(72.0 + 30.0 * i as f32, 590.0, 92.0 + 30.0 * i as f32, 610.0),
            );
            dict.set("AS", Object::Name(b"Off".to_vec()));
            widgets.push(doc.add_object(Object::Dictionary(dict)));
        }
        let mut field = Dictionary::new();
        field.set("FT", Object::Name(b"Btn".to_vec()));
        field.set("Ff", Object::Integer(1 << 15));
        field.set("T", Object::string_literal("NoAPChoice"));
        field.set("V", Object::Name(b"Off".to_vec()));
        field.set(
            "Kids",
            Object::Array(
                widgets
                    .iter()
                    .map(|id| Object::Reference(*id))
                    .collect::<Vec<_>>(),
            ),
        );
        let field_id = doc.add_object(Object::Dictionary(field));
        for w in &widgets {
            if let Ok(Object::Dictionary(d)) = doc.get_object_mut(*w) {
                d.set("Parent", Object::Reference(field_id));
            }
        }
        let src = finish_doc(
            &mut doc,
            "noapradiobool",
            widgets,
            vec![field_id],
            content_id,
            None,
        );
        let out = temp_path("noapradiobool-out");
        let mut values = BTreeMap::new();
        values.insert("NoAPChoice".to_string(), FieldValue::Bool(true));
        let err = fill_form(&src, &out, &values, false)
            .expect_err("boolean true on a 2-widget no-AP radio must fail");
        assert!(
            matches!(err, EditError::InvalidFieldValue { .. }),
            "{err:?}"
        );
        let msg = err.to_string();
        assert!(msg.contains("NoAPChoice"), "{msg}");
        assert!(msg.contains("boolean"), "{msg}");
        assert!(!out.exists(), "no output on ambiguous boolean");
        // Boolean false (Off) stays unambiguous and is accepted.
        let mut values = BTreeMap::new();
        values.insert("NoAPChoice".to_string(), FieldValue::Bool(false));
        fill_form(&src, &out, &values, false).expect("boolean false clears radio");
        let fields = list_fields(&out).expect("list");
        assert_eq!(fields[0].value.as_deref(), Some("Off"), "{fields:?}");
        for p in [&src, &out] {
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn flatten_bare_ap_stream_is_normalized_to_form_xobject() {
        // Round-2 blocker 1: an AP stream with a bare dict (no /Subtype,
        // no /BBox) must be normalized before the Do references it, or
        // real renderers (poppler) and razorpdf's own parser drop it.
        let mut doc = Document::with_version("1.7");
        let mut font = Dictionary::new();
        font.set("Type", Object::Name(b"Font".to_vec()));
        font.set("Subtype", Object::Name(b"Type1".to_vec()));
        font.set("BaseFont", Object::Name(b"Helvetica".to_vec()));
        let font_id = doc.add_object(Object::Dictionary(font));
        let content_id = crate::add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"BT /F1 11 Tf 72 700 Td (PageHead) Tj ET\n".to_vec(),
        );
        // Bare stream: empty dict — no /Subtype /Form, no /BBox.
        let ap_id = crate::add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"BT /F1 12 Tf 4 6 Td (BareAP42) Tj ET\n".to_vec(),
        );
        let mut ap = Dictionary::new();
        ap.set("N", Object::Reference(ap_id));
        let widget_id = merged_widget(
            &mut doc,
            "Tx",
            "BareField",
            Object::string_literal("BareAP42"),
            (72.0, 620.0, 272.0, 640.0),
            &[("AP", Object::Dictionary(ap))],
        );
        let src = finish_doc(
            &mut doc,
            "flatbareap",
            vec![widget_id],
            vec![widget_id],
            content_id,
            Some((b"F1", font_id)),
        );
        let before_bytes = std::fs::read(&src).expect("read input");
        let out = temp_path("flatbareap-out");
        fill_form(&src, &out, &BTreeMap::new(), true).expect("flatten bare AP");
        assert_eq!(std::fs::read(&src).expect("reread input"), before_bytes);
        // The baked XObject is the AP stream, now normalized.
        let flat = Document::load(&out).expect("reload flattened");
        let page_id = *flat.get_pages().get(&1).expect("page 1");
        let resources = crate::page_resources(&flat, page_id);
        let xobjects = resolve_dict(&flat, resources.get(b"XObject").expect("page XObjects"))
            .expect("XObject dict");
        let mut normalized = None;
        for (_, value) in xobjects.iter() {
            let Ok(xid) = value.as_reference() else {
                continue;
            };
            if let Ok(Object::Stream(stream)) = flat.get_object(xid) {
                let content = stream.decompressed_content().unwrap_or_default();
                if content.windows(8).any(|w| w == b"BareAP42") {
                    normalized = Some(stream.dict.clone());
                }
            }
        }
        let dict = normalized.expect("bare AP stream must be baked as an XObject");
        assert_eq!(
            dict.get(b"Subtype").ok(),
            Some(&Object::Name(b"Form".to_vec())),
            "/Subtype must be normalized to /Form: {dict:?}"
        );
        let bbox = rect_from_object(&flat, dict.get(b"BBox").expect("BBox"))
            .expect("BBox must be a valid rect");
        assert_eq!(
            bbox,
            [0.0, 0.0, 200.0, 20.0],
            "/BBox must default to [0 0 rect_w rect_h]"
        );
        // And it must still render/extract as page text.
        let page_content = page_content_bytes(&out);
        assert!(
            String::from_utf8_lossy(&page_content).contains(" Do"),
            "no Do invocation: {}",
            String::from_utf8_lossy(&page_content)
        );
        let bytes = std::fs::read(&out).expect("read flattened");
        let pages = razorpdf_core::extractor::extract_document(&bytes, "flattened-bare.pdf")
            .expect("extract flattened");
        let joined = pages
            .iter()
            .flat_map(|p| p.spans.iter().map(|s| s.text.as_str()))
            .collect::<Vec<_>>()
            .join(" ");
        assert!(joined.contains("BareAP42"), "extracted: {joined}");
        for p in [&src, &out] {
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn fill_radio_case_insensitive_export_match_beats_synonym() {
        // Minor: exports [Other, True]; value "true" must select the
        // export named True (case-insensitive exact match), not fall
        // through to the boolean synonym selecting the first option.
        let mut doc = Document::with_version("1.7");
        let content_id = crate::add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"BT /F1 11 Tf 72 700 Td (Case radio) Tj ET\n".to_vec(),
        );
        let off_id = crate::add_stream_object(&mut doc, Dictionary::new(), Vec::new());
        let mut widgets = Vec::new();
        for (i, export) in ["Other", "True"].iter().enumerate() {
            let on_id = crate::add_stream_object(
                &mut doc,
                Dictionary::new(),
                format!("mark{i}\n").into_bytes(),
            );
            let mut dict = Dictionary::new();
            dict.set("Type", Object::Name(b"Annot".to_vec()));
            dict.set("Subtype", Object::Name(b"Widget".to_vec()));
            dict.set(
                "Rect",
                rect(72.0 + 30.0 * i as f32, 590.0, 92.0 + 30.0 * i as f32, 610.0),
            );
            dict.set("AS", Object::Name(b"Off".to_vec()));
            let mut normal = Dictionary::new();
            normal.set(export.as_bytes(), Object::Reference(on_id));
            normal.set(b"Off", Object::Reference(off_id));
            let mut ap = Dictionary::new();
            ap.set("N", Object::Dictionary(normal));
            dict.set("AP", Object::Dictionary(ap));
            widgets.push(doc.add_object(Object::Dictionary(dict)));
        }
        let mut field = Dictionary::new();
        field.set("FT", Object::Name(b"Btn".to_vec()));
        field.set("Ff", Object::Integer(1 << 15));
        field.set("T", Object::string_literal("CaseChoice"));
        field.set("V", Object::Name(b"Off".to_vec()));
        field.set(
            "Kids",
            Object::Array(
                widgets
                    .iter()
                    .map(|id| Object::Reference(*id))
                    .collect::<Vec<_>>(),
            ),
        );
        let field_id = doc.add_object(Object::Dictionary(field));
        for w in &widgets {
            if let Ok(Object::Dictionary(d)) = doc.get_object_mut(*w) {
                d.set("Parent", Object::Reference(field_id));
            }
        }
        let src = finish_doc(
            &mut doc,
            "caseradio",
            widgets.clone(),
            vec![field_id],
            content_id,
            None,
        );
        let out = temp_path("caseradio-out");
        let mut values = BTreeMap::new();
        values.insert(
            "CaseChoice".to_string(),
            FieldValue::Text("true".to_string()),
        );
        fill_form(&src, &out, &values, false).expect("fill case-variant radio");
        let doc = Document::load(&out).expect("reload");
        let field = doc.get_dictionary(field_id).expect("field dict");
        assert_eq!(
            dict_get_name(field, b"V").as_deref(),
            Some(b"True".as_slice()),
            "/V must be the export named True"
        );
        assert_eq!(widget_as(&doc, widgets[0]), "Off", "Other widget");
        assert_eq!(widget_as(&doc, widgets[1]), "True", "True widget selected");
        for p in [&src, &out] {
            let _ = std::fs::remove_file(p);
        }
    }

    fn ap_with_text(doc: &mut Document, text: &str) -> Object {
        let mut ap_dict = Dictionary::new();
        ap_dict.set("Type", Object::Name(b"XObject".to_vec()));
        ap_dict.set("Subtype", Object::Name(b"Form".to_vec()));
        ap_dict.set(
            "BBox",
            Object::Array(vec![
                Object::Integer(0),
                Object::Integer(0),
                Object::Integer(200),
                Object::Integer(20),
            ]),
        );
        let ap_id = crate::add_stream_object(
            doc,
            ap_dict,
            format!("BT /Helv 12 Tf 4 6 Td ({text}) Tj ET\n").into_bytes(),
        );
        let mut ap = Dictionary::new();
        ap.set("N", Object::Reference(ap_id));
        Object::Dictionary(ap)
    }

    #[test]
    fn flatten_reversed_rect_bakes_value_n8() {
        // /Rect [300 640 72 620]: the two corners are legal in any order
        // (PDF Rect = two opposite corners). Pre-fix flatten computed a
        // negative width and dropped the value after detaching.
        let mut doc = Document::with_version("1.7");
        let content_id = crate::add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"BT /F1 11 Tf 72 700 Td (PageHead) Tj ET\n".to_vec(),
        );
        let reversed_ap = ap_with_text(&mut doc, "ReversedRectVal");
        let reversed_id = merged_widget(
            &mut doc,
            "Tx",
            "ReversedField",
            Object::string_literal("ReversedRectVal"),
            (300.0, 640.0, 72.0, 620.0),
            &[("AP", reversed_ap)],
        );
        let normal_ap = ap_with_text(&mut doc, "NormalRectVal");
        let normal_id = merged_widget(
            &mut doc,
            "Tx",
            "NormalField",
            Object::string_literal("NormalRectVal"),
            (72.0, 580.0, 272.0, 600.0),
            &[("AP", normal_ap)],
        );
        let src = finish_doc(
            &mut doc,
            "flatrevrect",
            vec![reversed_id, normal_id],
            vec![reversed_id, normal_id],
            content_id,
            None,
        );
        let out = temp_path("flatrevrect-out");
        fill_form(&src, &out, &BTreeMap::new(), true).expect("flatten reversed rect");
        let as_text = String::from_utf8_lossy(&page_content_bytes(&out)).into_owned();
        assert!(
            as_text.contains("NormalRectVal"),
            "N8 control: normal rect field must bake: {as_text}"
        );
        assert!(
            as_text.contains("ReversedRectVal"),
            "N8: reversed /Rect field value was dropped on flatten: {as_text}"
        );
        for p in [&src, &out] {
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn flatten_invisible_flag_widget_is_baked_hidden_and_noview_skipped_n16() {
        // /F 1 (Invisible) applies only to non-widget annotations: a
        // widget with /F 1 is visible in viewers and must bake. Only
        // Hidden (2) and NoView (32) are hidden for widgets; /F 36
        // (Print|NoView) is skipped as hidden. Pre-fix the mask
        // included bit 1, so the /F 1 field was dropped.
        let mut doc = Document::with_version("1.7");
        let content_id = crate::add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"BT /F1 11 Tf 72 700 Td (PageHead) Tj ET\n".to_vec(),
        );
        let inv_ap = ap_with_text(&mut doc, "InvisibleFlagVal");
        let inv_id = merged_widget(
            &mut doc,
            "Tx",
            "InvisibleFlagField",
            Object::string_literal("InvisibleFlagVal"),
            (72.0, 640.0, 272.0, 660.0),
            &[("AP", inv_ap), ("F", Object::Integer(1))],
        );
        let print_ap = ap_with_text(&mut doc, "PrintNoViewVal");
        let print_id = merged_widget(
            &mut doc,
            "Tx",
            "PrintNoViewField",
            Object::string_literal("PrintNoViewVal"),
            (72.0, 610.0, 272.0, 630.0),
            &[("AP", print_ap), ("F", Object::Integer(36))],
        );
        let hidden_ap = ap_with_text(&mut doc, "HiddenBitVal");
        let hidden_id = merged_widget(
            &mut doc,
            "Tx",
            "HiddenBitField",
            Object::string_literal("HiddenBitVal"),
            (72.0, 580.0, 272.0, 600.0),
            &[("AP", hidden_ap), ("F", Object::Integer(2))],
        );
        let src = finish_doc(
            &mut doc,
            "flatinvis",
            vec![inv_id, print_id, hidden_id],
            vec![inv_id, print_id, hidden_id],
            content_id,
            None,
        );
        let out = temp_path("flatinvis-out");
        let report =
            fill_form_with_report(&src, &out, &BTreeMap::new(), true).expect("flatten flags");
        assert!(
            report
                .hidden_skipped
                .contains(&"PrintNoViewField".to_string()),
            "N16: /F 36 (NoView) skip must be reported, got {:?}",
            report.hidden_skipped
        );
        assert!(
            report
                .hidden_skipped
                .contains(&"HiddenBitField".to_string()),
            "N16: /F 2 (Hidden) skip must be reported, got {:?}",
            report.hidden_skipped
        );
        assert!(
            !report
                .hidden_skipped
                .contains(&"InvisibleFlagField".to_string()),
            "N16: /F 1 widget is visible and must NOT be reported hidden, got {:?}",
            report.hidden_skipped
        );
        let as_text = String::from_utf8_lossy(&page_content_bytes(&out)).into_owned();
        assert!(
            as_text.contains("InvisibleFlagVal"),
            "N16: widget with /F 1 (Invisible, non-widget-only flag) must bake: {as_text}"
        );
        assert!(
            !as_text.contains("PrintNoViewVal"),
            "N16: /F 36 (NoView) widget must not bake: {as_text}"
        );
        assert!(
            !as_text.contains("HiddenBitVal"),
            "N16: /F 2 (Hidden) widget must not bake: {as_text}"
        );
        for p in [&src, &out] {
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn flatten_many_widgets_wraps_page_once_n7() {
        // 40 widgets on one page must produce ONE page-level q wrap, not
        // 40 nested q (PDF architectural limit is 28). Pre-fix each
        // widget re-wrapped the page: 40 leading "q\n" in the content.
        // Widget Do lines are "q <matrix> cm" (q + space), so counting
        // the exact bytes "q\n" counts only page wraps.
        let mut doc = Document::with_version("1.7");
        let content_id = crate::add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"BT /F1 11 Tf 72 700 Td (PageHead) Tj ET\n".to_vec(),
        );
        let mut ids = Vec::new();
        for i in 0..40 {
            let marker = format!("Flat{i}");
            let ap = ap_with_text(&mut doc, &marker);
            let y = 700.0 - 15.0 * i as f32;
            ids.push(merged_widget(
                &mut doc,
                "Tx",
                &format!("Field{i}"),
                Object::string_literal(marker.as_str()),
                (72.0, y, 272.0, y + 10.0),
                &[("AP", ap)],
            ));
        }
        let src = finish_doc(&mut doc, "flatmany", ids.clone(), ids, content_id, None);
        let out = temp_path("flatmany-out");
        fill_form(&src, &out, &BTreeMap::new(), true).expect("flatten many");
        let content = page_content_bytes(&out);
        let as_text = String::from_utf8_lossy(&content).into_owned();
        for i in 0..40 {
            let marker = format!("Flat{i}");
            assert!(
                as_text.contains(&marker),
                "N7: baked marker {marker} missing (non-vacuity guard)"
            );
        }
        let wraps = content.windows(2).filter(|w| *w == b"q\n").count();
        assert_eq!(
            wraps, 1,
            "N7: expected exactly 1 page-level q wrap for 40 widgets, got {wraps}: {as_text}"
        );
        for p in [&src, &out] {
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn pushbutton_field_is_not_a_checkbox_d25() {
        // D25: /Ff bit 17 (1<<16) is the pushbutton flag. Pre-fix such a
        // field classified as Checkbox and fill wrote /V Yes.
        let mut doc = Document::with_version("1.7");
        let content_id = crate::add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"BT /F1 11 Tf 72 700 Td (Push page) Tj ET\n".to_vec(),
        );
        let push_id = merged_widget(
            &mut doc,
            "Btn",
            "ResetBtn",
            Object::Name(b"Off".to_vec()),
            (72.0, 590.0, 120.0, 614.0),
            &[
                ("Ff", Object::Integer(1 << 16)),
                ("AS", Object::Name(b"Off".to_vec())),
            ],
        );
        let src = finish_doc(
            &mut doc,
            "pushbtn",
            vec![push_id],
            vec![push_id],
            content_id,
            None,
        );
        let fields = list_fields(&src).expect("list pushbutton");
        assert_eq!(fields.len(), 1, "{fields:?}");
        assert_eq!(
            serde_json::to_string(&fields[0].field_type).expect("serialize type"),
            "\"pushbutton\"",
            "D25: pushbutton must not be reported as checkbox: {fields:?}"
        );
        let out = temp_path("pushbtn-out");
        let mut values = BTreeMap::new();
        values.insert("ResetBtn".to_string(), FieldValue::Bool(true));
        let err = fill_form(&src, &out, &values, false)
            .expect_err("D25: filling a pushbutton must be unsupported");
        assert!(
            matches!(err, EditError::UnsupportedField { .. }),
            "D25: expected UnsupportedField, got {err:?}"
        );
        let msg = err.to_string();
        assert!(msg.contains("ResetBtn"), "{msg}");
        assert!(msg.contains("pushbutton"), "{msg}");
        assert!(!out.exists(), "no output on pushbutton fill");
        let _ = std::fs::remove_file(&src);
    }

    #[test]
    fn radio_flag_inherited_from_parent_field_d25() {
        // D25: /Ff is inheritable. Parent carries FT Btn + radio bit;
        // the leaf child field carries neither. Pre-fix the leaf read
        // local /Ff only (0) and classified as Checkbox.
        let mut doc = Document::with_version("1.7");
        let content_id = crate::add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"BT /F1 11 Tf 72 700 Td (Inherited radio) Tj ET\n".to_vec(),
        );
        let mut widgets = Vec::new();
        for i in 0..2 {
            let mut dict = Dictionary::new();
            dict.set("Type", Object::Name(b"Annot".to_vec()));
            dict.set("Subtype", Object::Name(b"Widget".to_vec()));
            dict.set(
                "Rect",
                rect(72.0 + 30.0 * i as f32, 590.0, 92.0 + 30.0 * i as f32, 610.0),
            );
            dict.set("AS", Object::Name(b"Off".to_vec()));
            widgets.push(doc.add_object(Object::Dictionary(dict)));
        }
        let mut child = Dictionary::new();
        child.set("T", Object::string_literal("InheritedChoice"));
        child.set("V", Object::Name(b"Off".to_vec()));
        child.set(
            "Kids",
            Object::Array(
                widgets
                    .iter()
                    .map(|id| Object::Reference(*id))
                    .collect::<Vec<_>>(),
            ),
        );
        let child_id = doc.add_object(Object::Dictionary(child));
        let mut parent = Dictionary::new();
        parent.set("FT", Object::Name(b"Btn".to_vec()));
        parent.set("Ff", Object::Integer(1 << 15));
        parent.set("T", Object::string_literal("Group"));
        parent.set("Kids", Object::Array(vec![Object::Reference(child_id)]));
        let parent_id = doc.add_object(Object::Dictionary(parent));
        for w in &widgets {
            if let Ok(Object::Dictionary(d)) = doc.get_object_mut(*w) {
                d.set("Parent", Object::Reference(child_id));
            }
        }
        if let Ok(Object::Dictionary(d)) = doc.get_object_mut(child_id) {
            d.set("Parent", Object::Reference(parent_id));
        }
        let src = finish_doc(
            &mut doc,
            "inheritedradio",
            widgets,
            vec![parent_id],
            content_id,
            None,
        );
        let fields = list_fields(&src).expect("list inherited radio");
        assert_eq!(fields.len(), 1, "{fields:?}");
        assert_eq!(fields[0].name, "Group.InheritedChoice", "{fields:?}");
        assert_eq!(
            fields[0].field_type,
            FieldType::Radio,
            "D25: radio bit on the parent must classify the leaf as radio: {fields:?}"
        );
        // And the radio semantics apply: boolean true is ambiguous.
        let out = temp_path("inheritedradio-out");
        let mut values = BTreeMap::new();
        values.insert("Group.InheritedChoice".to_string(), FieldValue::Bool(true));
        let err = fill_form(&src, &out, &values, false)
            .expect_err("D25: boolean true on inherited multi-widget radio must fail");
        assert!(
            matches!(err, EditError::InvalidFieldValue { .. }),
            "D25: expected InvalidFieldValue, got {err:?}"
        );
        assert!(err.to_string().contains("boolean"), "{err}");
        assert!(!out.exists(), "no output on ambiguous boolean");
        let _ = std::fs::remove_file(&src);
    }

    #[test]
    fn duplicate_field_names_all_fill_d25() {
        // D25: two distinct field objects sharing one full name.
        // Pre-fix the by-name map kept only the last, so the first
        // field kept its old value.
        let mut doc = Document::with_version("1.7");
        let content_id = crate::add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"BT /F1 11 Tf 72 700 Td (Dup page) Tj ET\n".to_vec(),
        );
        let first = merged_widget(
            &mut doc,
            "Tx",
            "DupName",
            Object::string_literal("FirstOld"),
            (72.0, 620.0, 300.0, 640.0),
            &[("DA", Object::string_literal("/Helv 12 Tf 0 g"))],
        );
        let second = merged_widget(
            &mut doc,
            "Tx",
            "DupName",
            Object::string_literal("SecondOld"),
            (72.0, 580.0, 300.0, 600.0),
            &[("DA", Object::string_literal("/Helv 12 Tf 0 g"))],
        );
        let src = finish_doc(
            &mut doc,
            "dupname",
            vec![first, second],
            vec![first, second],
            content_id,
            None,
        );
        let before = list_fields(&src).expect("list duplicates before");
        assert_eq!(before.len(), 2, "{before:?}");
        assert!(before.iter().all(|f| f.name == "DupName"), "{before:?}");
        let out = temp_path("dupname-out");
        let mut values = BTreeMap::new();
        values.insert(
            "DupName".to_string(),
            FieldValue::Text("BothFilled".to_string()),
        );
        fill_form(&src, &out, &values, false).expect("fill duplicates");
        let fields = list_fields(&out).expect("list duplicates after");
        assert_eq!(fields.len(), 2, "{fields:?}");
        assert!(
            fields
                .iter()
                .all(|f| f.value.as_deref() == Some("BothFilled")),
            "D25: every field sharing the name must be filled: {fields:?}"
        );
        for p in [&src, &out] {
            let _ = std::fs::remove_file(p);
        }
    }

    /// Two SEPARATE radio fields sharing the name `choice`, exporting
    /// `A` and `B` respectively (merged field/widgets).
    /// Returns (path, [field/widget id for A, id for B]).
    fn duplicate_radio_fixture(tag: &str) -> (PathBuf, Vec<ObjectId>) {
        let mut doc = Document::with_version("1.7");
        let content_id = crate::add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"BT /F1 11 Tf 72 700 Td (Duplicate radios) Tj ET\n".to_vec(),
        );
        let off_id = crate::add_stream_object(&mut doc, Dictionary::new(), Vec::new());
        let mut ids = Vec::new();
        for (export, y) in [("A", 590.0f32), ("B", 560.0f32)] {
            let on_id = crate::add_stream_object(
                &mut doc,
                Dictionary::new(),
                format!("mark-{export}\n").into_bytes(),
            );
            let mut normal = Dictionary::new();
            normal.set(export.as_bytes(), Object::Reference(on_id));
            normal.set(b"Off", Object::Reference(off_id));
            let mut ap = Dictionary::new();
            ap.set("N", Object::Dictionary(normal));
            ids.push(merged_widget(
                &mut doc,
                "Btn",
                "choice",
                Object::Name(b"Off".to_vec()),
                (72.0, y, 92.0, y + 20.0),
                &[
                    ("Ff", Object::Integer(1 << 15)),
                    ("AS", Object::Name(b"Off".to_vec())),
                    ("AP", Object::Dictionary(ap)),
                ],
            ));
        }
        let src = finish_doc(&mut doc, tag, ids.clone(), ids.clone(), content_id, None);
        (src, ids)
    }

    #[test]
    fn duplicate_named_radios_fill_by_group_export_n10() {
        // N10: two separate radio fields named `choice` (exports A/B).
        // Filling "B" must validate against the whole name group, switch
        // B on and A off (and vice versa) — pre-fix it failed on the
        // first field with "unknown export value".
        let (src, ids) = duplicate_radio_fixture("dupradio");
        let (a_id, b_id) = (ids[0], ids[1]);
        for (given, on_id, off_id, on_name) in [("B", b_id, a_id, "B"), ("A", a_id, b_id, "A")] {
            let out = temp_path(&format!("dupradio-{given}"));
            let mut values = BTreeMap::new();
            values.insert("choice".to_string(), FieldValue::Text(given.to_string()));
            fill_form(&src, &out, &values, false)
                .unwrap_or_else(|e| panic!("N10: filling {given} must succeed: {e}"));
            let doc = Document::load(&out).expect("reload dup radio fill");
            let on_v =
                dict_get_name(doc.get_dictionary(on_id).expect("on field"), b"V").expect("on /V");
            let off_v = dict_get_name(doc.get_dictionary(off_id).expect("off field"), b"V")
                .expect("off /V");
            assert_eq!(
                String::from_utf8_lossy(&on_v),
                on_name,
                "N10: matching field /V must be {on_name}"
            );
            assert_eq!(
                String::from_utf8_lossy(&off_v),
                "Off",
                "N10: non-matching duplicate radio field must be switched off"
            );
            assert_eq!(widget_as(&doc, on_id), on_name, "N10: matching widget AS");
            assert_eq!(
                widget_as(&doc, off_id),
                "Off",
                "N10: non-matching widget AS"
            );
            let _ = std::fs::remove_file(&out);
        }

        // Boolean true cannot name a member of a multi-option radio
        // group: typed error naming the group's accepted exports,
        // never both-on. Boolean false clears the whole group.
        let out = temp_path("dupradio-booltrue");
        let mut values = BTreeMap::new();
        values.insert("choice".to_string(), FieldValue::Bool(true));
        let err = fill_form(&src, &out, &values, false)
            .expect_err("N10: boolean true on a duplicate-named radio group must fail");
        assert!(
            matches!(err, EditError::InvalidFieldValue { .. }),
            "N10: {err:?}"
        );
        let msg = err.to_string();
        assert!(msg.contains("choice"), "N10: {msg}");
        assert!(msg.contains("boolean"), "N10: {msg}");
        assert!(
            msg.contains('A'),
            "N10: group exports must be listed: {msg}"
        );
        assert!(
            msg.contains('B'),
            "N10: group exports must be listed: {msg}"
        );
        assert!(!out.exists(), "N10: no output on ambiguous boolean true");

        let mut values = BTreeMap::new();
        values.insert("choice".to_string(), FieldValue::Bool(false));
        fill_form(&src, &out, &values, false).expect("N10: boolean false clears the group");
        let doc = Document::load(&out).expect("reload bool false");
        for id in [a_id, b_id] {
            assert_eq!(widget_as(&doc, id), "Off", "N10: bool false switches off");
        }
        let _ = std::fs::remove_file(&out);

        // Unknown export: the error lists the WHOLE group's exports.
        let out = temp_path("dupradio-bogus");
        let mut values = BTreeMap::new();
        values.insert("choice".to_string(), FieldValue::Text("Bogus".to_string()));
        let err =
            fill_form(&src, &out, &values, false).expect_err("N10: unknown group export must fail");
        let msg = err.to_string();
        assert!(
            msg.contains('A') && msg.contains('B') && msg.contains("Bogus"),
            "N10: error must name group exports A and B: {msg}"
        );
        assert!(!out.exists(), "N10: no output on unknown export");
        let _ = std::fs::remove_file(&src);
    }

    fn ap_with_bbox_matrix(
        doc: &mut Document,
        text: &str,
        bbox: [i32; 4],
        matrix: Option<[f32; 6]>,
    ) -> Object {
        let mut ap_dict = Dictionary::new();
        ap_dict.set("Type", Object::Name(b"XObject".to_vec()));
        ap_dict.set("Subtype", Object::Name(b"Form".to_vec()));
        ap_dict.set(
            "BBox",
            Object::Array(
                bbox.iter()
                    .map(|v| Object::Integer(i64::from(*v)))
                    .collect::<Vec<_>>(),
            ),
        );
        if let Some(m) = matrix {
            ap_dict.set(
                "Matrix",
                Object::Array(m.iter().map(|v| Object::Real(*v)).collect::<Vec<_>>()),
            );
        }
        let ap_id = crate::add_stream_object(
            doc,
            ap_dict,
            format!("BT /Helv 12 Tf 4 6 Td ({text}) Tj ET\n").into_bytes(),
        );
        let mut ap = Dictionary::new();
        ap.set("N", Object::Reference(ap_id));
        Object::Dictionary(ap)
    }

    #[test]
    fn flatten_ap_bbox_differing_from_rect_scales_placement_d8() {
        // D8 (0.4.1 review §4): Rect is 200x20 at (72,620); AP /BBox is
        // [10 5 110 25] (100x20, origin 10,5), no /Matrix.
        // Expected cm: sx=200/100=2, sy=1, tx=72-10*2=52, ty=620-5=615.
        let mut doc = Document::with_version("1.7");
        let content_id = crate::add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"BT /F1 11 Tf 72 700 Td (PageHead) Tj ET\n".to_vec(),
        );
        let ap = ap_with_bbox_matrix(&mut doc, "BBoxScaled", [10, 5, 110, 25], None);
        let widget_id = merged_widget(
            &mut doc,
            "Tx",
            "BBoxField",
            Object::string_literal("BBoxScaled"),
            (72.0, 620.0, 272.0, 640.0),
            &[("AP", ap)],
        );
        let src = finish_doc(
            &mut doc,
            "flatbbox",
            vec![widget_id],
            vec![widget_id],
            content_id,
            None,
        );
        let out = temp_path("flatbbox-out");
        fill_form(&src, &out, &BTreeMap::new(), true).expect("flatten bbox AP");
        let as_text = String::from_utf8_lossy(&page_content_bytes(&out)).into_owned();
        assert!(
            as_text.contains("BBoxScaled"),
            "D8 control: AP text must be baked (non-vacuity): {as_text}"
        );
        assert!(
            as_text.contains("q 2 0 0 1 52 615 cm /RZPDELFlat1 Do Q"),
            "D8: BBox must scale/translate onto Rect (sx=2, tx=52, ty=615): {as_text}"
        );
        for p in [&src, &out] {
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn flatten_ap_matrix_transforms_bbox_placement_d8() {
        // D8: AP /BBox [0 0 100 10] with /Matrix [2 0 0 2 10 0]
        // transforms to x 10..210, y 0..20. Rect 200x20 at (72,620)
        // expects sx=1, sy=1, tx=72-10=62, ty=620. Ignoring /Matrix
        // would give sx=2, tx=72.
        let mut doc = Document::with_version("1.7");
        let content_id = crate::add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"BT /F1 11 Tf 72 700 Td (PageHead) Tj ET\n".to_vec(),
        );
        let ap = ap_with_bbox_matrix(
            &mut doc,
            "MatrixScaled",
            [0, 0, 100, 10],
            Some([2.0, 0.0, 0.0, 2.0, 10.0, 0.0]),
        );
        let widget_id = merged_widget(
            &mut doc,
            "Tx",
            "MatrixField",
            Object::string_literal("MatrixScaled"),
            (72.0, 620.0, 272.0, 640.0),
            &[("AP", ap)],
        );
        let src = finish_doc(
            &mut doc,
            "flatmatrix",
            vec![widget_id],
            vec![widget_id],
            content_id,
            None,
        );
        let out = temp_path("flatmatrix-out");
        fill_form(&src, &out, &BTreeMap::new(), true).expect("flatten matrix AP");
        let as_text = String::from_utf8_lossy(&page_content_bytes(&out)).into_owned();
        assert!(
            as_text.contains("MatrixScaled"),
            "D8 control: AP text must be baked (non-vacuity): {as_text}"
        );
        assert!(
            as_text.contains("q 1 0 0 1 62 620 cm /RZPDELFlat1 Do Q"),
            "D8: Matrix-transformed BBox must map onto Rect (sx=1, tx=62): {as_text}"
        );
        for p in [&src, &out] {
            let _ = std::fs::remove_file(p);
        }
    }

    // ---- 0.4.7 fix B (opus-review §3): N2/N3/N4/N9/N10 + P3 pins ----

    fn single_text_fixture(
        tag: &str,
        name: &str,
        ft: &str,
        value: Object,
        ap_content: Option<&[u8]>,
        rects: (f32, f32, f32, f32),
        extra: &[(&str, Object)],
    ) -> (PathBuf, ObjectId) {
        let mut doc = Document::with_version("1.7");
        let content_id = crate::add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"BT /F1 11 Tf 72 700 Td (PageHead) Tj ET\n".to_vec(),
        );
        let mut extras: Vec<(&str, Object)> =
            vec![("DA", Object::string_literal("/Helv 12 Tf 0 g"))];
        if let Some(bytes) = ap_content {
            let ap_id = crate::add_stream_object(&mut doc, Dictionary::new(), bytes.to_vec());
            let mut ap = Dictionary::new();
            ap.set("N", Object::Reference(ap_id));
            extras.push(("AP", Object::Dictionary(ap)));
        }
        extras.extend(extra.iter().cloned());
        let widget_id = merged_widget(&mut doc, ft, name, value, rects, &extras);
        let src = finish_doc(
            &mut doc,
            tag,
            vec![widget_id],
            vec![widget_id],
            content_id,
            None,
        );
        (src, widget_id)
    }

    fn set_acroform_entries(path: &Path, entries: &[(&str, Object)]) {
        let mut doc = Document::load(path).expect("reload for acro mutate");
        let catalog_id = doc
            .trailer
            .get(b"Root")
            .and_then(Object::as_reference)
            .expect("catalog id");
        {
            let catalog = doc.get_dictionary_mut(catalog_id).expect("catalog");
            if let Ok(Object::Dictionary(acro)) = catalog.get_mut(b"AcroForm") {
                for (key, val) in entries {
                    acro.set(*key, val.clone());
                }
            }
        }
        doc.save(path).expect("save acro mutate");
    }

    #[test]
    fn n2_drawless_appearances_are_regenerated_and_baked() {
        // N2: /AP streams that draw nothing (/Tx BMC EMC, q Q, newline)
        // must be treated as empty, regenerated from /V, and baked.
        for (label, ap_bytes) in [
            ("txbmc", &b"/Tx BMC EMC\n"[..]),
            ("qq", &b"q Q\n"[..]),
            ("nl", &b"\n"[..]),
        ] {
            let (src, _id) = single_text_fixture(
                &format!("n2drawless{label}"),
                "Drawless",
                "Tx",
                Object::string_literal("KeepMe99"),
                Some(ap_bytes),
                (72.0, 620.0, 300.0, 640.0),
                &[],
            );
            let out = temp_path(&format!("n2drawless{label}-out"));
            let report = fill_form_with_report(&src, &out, &BTreeMap::new(), true)
                .expect("flatten drawless AP");
            assert!(
                report.unflattenable.is_empty(),
                "N2 {label}: drawless field must be regenerated, not kept: {report:?}"
            );
            assert!(
                list_fields(&out).expect("list").is_empty(),
                "N2 {label}: field must be flattened away"
            );
            let content = page_content_bytes(&out);
            assert!(
                content.windows(8).any(|w| w == b"KeepMe99"),
                "N2 {label}: value vanished behind a drawless AP: {}",
                String::from_utf8_lossy(&content)
            );
            let _ = std::fs::remove_file(&src);
            let _ = std::fs::remove_file(&out);
        }
    }

    #[test]
    fn n2_need_appearances_regenerates_stale_appearance() {
        // N2: with /NeedAppearances true, a drawable-but-stale AP is
        // regenerated from /V instead of baking the stale text.
        let (src, _id) = single_text_fixture(
            "n2needapp",
            "Stale",
            "Tx",
            Object::string_literal("FreshNew99"),
            Some(b"BT /Helv 12 Tf 4 6 Td (StaleOld99) Tj ET\n"),
            (72.0, 620.0, 300.0, 640.0),
            &[],
        );
        set_acroform_entries(&src, &[("NeedAppearances", Object::Boolean(true))]);
        let out = temp_path("n2needapp-out");
        let report =
            fill_form_with_report(&src, &out, &BTreeMap::new(), true).expect("flatten stale AP");
        assert!(report.unflattenable.is_empty(), "N2 stale: {report:?}");
        let content = page_content_bytes(&out);
        let as_text = String::from_utf8_lossy(&content).into_owned();
        assert!(
            as_text.contains("FreshNew99"),
            "N2: /NeedAppearances value not baked: {as_text}"
        );
        assert!(
            !as_text.contains("StaleOld99"),
            "N2: stale appearance baked despite /NeedAppearances: {as_text}"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn n3_non_winansi_value_is_kept_and_reported_not_baked_as_question_marks() {
        // N3: a /V with characters outside WinAnsi (東京) and a missing
        // or empty /AP must be kept live + reported, never baked as `??`.
        for (label, ap) in [("noap", None), ("emptyap", Some(&b""[..]))] {
            let (src, _id) = single_text_fixture(
                &format!("n3{label}"),
                "NonWinAnsi",
                "Tx",
                encode_pdf_text("東京"),
                ap,
                (72.0, 620.0, 300.0, 640.0),
                &[],
            );
            let out = temp_path(&format!("n3{label}-out"));
            let report = fill_form_with_report(&src, &out, &BTreeMap::new(), true)
                .expect("flatten non-WinAnsi field");
            assert_eq!(
                report.unflattenable,
                vec!["NonWinAnsi".to_string()],
                "N3 {label}: non-WinAnsi valued field must be reported: {report:?}"
            );
            let fields = list_fields(&out).expect("list kept");
            assert_eq!(
                fields.len(),
                1,
                "N3 {label}: field must survive: {fields:?}"
            );
            assert_eq!(
                fields[0].value.as_deref(),
                Some("東京"),
                "N3 {label}: original value must survive byte-for-byte: {fields:?}"
            );
            let content = page_content_bytes(&out);
            assert!(
                !content.windows(2).any(|w| w == b"??"),
                "N3 {label}: value baked as ??: {}",
                String::from_utf8_lossy(&content)
            );
            let _ = std::fs::remove_file(&src);
            let _ = std::fs::remove_file(&out);
        }
    }

    #[test]
    fn n4_array_and_stream_values_are_kept_and_reported() {
        // N4a: multi-select list /V [(A) (B)] with an empty /AP.
        let (src, _id) = single_text_fixture(
            "n4array",
            "MultiPick",
            "Ch",
            Object::Array(vec![
                Object::string_literal("AlphaSel"),
                Object::string_literal("BetaSel"),
            ]),
            Some(&b""[..]),
            (72.0, 620.0, 300.0, 640.0),
            &[],
        );
        let out = temp_path("n4array-out");
        let report =
            fill_form_with_report(&src, &out, &BTreeMap::new(), true).expect("flatten array /V");
        assert_eq!(
            report.unflattenable,
            vec!["MultiPick".to_string()],
            "N4 array: field must be reported: {report:?}"
        );
        let fields = list_fields(&out).expect("list kept array");
        assert_eq!(
            fields.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(),
            vec!["MultiPick"],
            "N4 array: field must survive: {fields:?}"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);

        // N4b: rich-text /V held in a stream, empty /AP.
        let mut doc = Document::with_version("1.7");
        let content_id = crate::add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"BT /F1 11 Tf 72 700 Td (PageHead) Tj ET\n".to_vec(),
        );
        let rich_id =
            crate::add_stream_object(&mut doc, Dictionary::new(), b"<p>RichStream99</p>".to_vec());
        let ap_id = crate::add_stream_object(&mut doc, Dictionary::new(), Vec::new());
        let mut ap = Dictionary::new();
        ap.set("N", Object::Reference(ap_id));
        let widget_id = merged_widget(
            &mut doc,
            "Tx",
            "RichField",
            Object::Reference(rich_id),
            (72.0, 620.0, 300.0, 640.0),
            &[
                ("AP", Object::Dictionary(ap)),
                ("DA", Object::string_literal("/Helv 12 Tf 0 g")),
            ],
        );
        let src = finish_doc(
            &mut doc,
            "n4stream",
            vec![widget_id],
            vec![widget_id],
            content_id,
            None,
        );
        let out = temp_path("n4stream-out");
        let report =
            fill_form_with_report(&src, &out, &BTreeMap::new(), true).expect("flatten stream /V");
        assert_eq!(
            report.unflattenable,
            vec!["RichField".to_string()],
            "N4 stream: field must be reported: {report:?}"
        );
        let fields = list_fields(&out).expect("list kept stream");
        assert_eq!(
            fields.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(),
            vec!["RichField"],
            "N4 stream: field must survive: {fields:?}"
        );
        assert!(
            !page_content_bytes(&out)
                .windows(12)
                .any(|w| w == b"RichStream99"),
            "N4 stream: rich value must be kept live, not baked to page"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn n9_password_field_is_kept_not_baked_in_clear_text() {
        // N9: password fields (/Ff bit 14 = 8192) are KEPT live and
        // reported on flatten — never baked as readable page text.
        // A normal sibling proves flatten actually ran (Control99 baked).
        let mut doc = Document::with_version("1.7");
        let content_id = crate::add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"BT /F1 11 Tf 72 700 Td (PageHead) Tj ET\n".to_vec(),
        );
        let pw_ap_id = crate::add_stream_object(&mut doc, Dictionary::new(), Vec::new());
        let mut pw_ap = Dictionary::new();
        pw_ap.set("N", Object::Reference(pw_ap_id));
        let pw_id = merged_widget(
            &mut doc,
            "Tx",
            "PwField",
            Object::string_literal("Secret99"),
            (72.0, 620.0, 300.0, 640.0),
            &[
                ("AP", Object::Dictionary(pw_ap)),
                ("DA", Object::string_literal("/Helv 12 Tf 0 g")),
                ("Ff", Object::Integer(8192)),
            ],
        );
        let ctrl_ap = ap_with_bbox_matrix(&mut doc, "Control99", [0, 0, 200, 20], None);
        let ctrl_id = merged_widget(
            &mut doc,
            "Tx",
            "Control",
            Object::string_literal("Control99"),
            (72.0, 580.0, 300.0, 600.0),
            &[("AP", ctrl_ap)],
        );
        let src = finish_doc(
            &mut doc,
            "n9pw",
            vec![pw_id, ctrl_id],
            vec![pw_id, ctrl_id],
            content_id,
            None,
        );
        let out = temp_path("n9pw-out");
        let report =
            fill_form_with_report(&src, &out, &BTreeMap::new(), true).expect("flatten password");
        assert_eq!(
            report.unflattenable,
            vec!["PwField".to_string()],
            "N9: password field must be kept + reported: {report:?}"
        );
        let content = page_content_bytes(&out);
        let as_text = String::from_utf8_lossy(&content).into_owned();
        assert!(
            as_text.contains("Control99"),
            "N9 control: sibling was not baked (flatten did not run): {as_text}"
        );
        assert!(
            !as_text.contains("Secret99"),
            "N9: password value printed in clear text: {as_text}"
        );
        let fields = list_fields(&out).expect("list kept password");
        assert_eq!(
            fields.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(),
            vec!["PwField"],
            "N9: only the password field may remain: {fields:?}"
        );
        assert_eq!(
            fields[0].value.as_deref(),
            Some("Secret99"),
            "N9: kept password field keeps its /V: {fields:?}"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn n10_retained_acroform_drops_xfa_sigflags_and_filters_co() {
        // N10: when /Fields is rewritten for survivors, /XFA and
        // /SigFlags are removed and /CO is filtered to survivors.
        let mut doc = Document::with_version("1.7");
        let content_id = crate::add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"BT /F1 11 Tf 72 700 Td (PageHead) Tj ET\n".to_vec(),
        );
        let survivor_id = merged_widget(
            &mut doc,
            "Tx",
            "Survivor",
            Object::string_literal("KeepMe99"),
            (72.0, 620.0, 72.0, 640.0),
            &[("DA", Object::string_literal("/Helv 12 Tf 0 g"))],
        );
        let flat_ap = ap_with_bbox_matrix(&mut doc, "Normal99", [0, 0, 200, 20], None);
        let normal_id = merged_widget(
            &mut doc,
            "Tx",
            "Normal",
            Object::string_literal("Normal99"),
            (72.0, 580.0, 300.0, 600.0),
            &[("AP", flat_ap)],
        );
        let src = finish_doc(
            &mut doc,
            "n10acro",
            vec![survivor_id, normal_id],
            vec![survivor_id, normal_id],
            content_id,
            None,
        );
        // Discover the reloaded field refs from /Fields, then plant
        // /XFA + /SigFlags + /CO (survivor + normal) on the AcroForm.
        let planted: Vec<ObjectId> = {
            let reloaded = Document::load(&src).expect("reload plant");
            let catalog_id = reloaded
                .trailer
                .get(b"Root")
                .and_then(Object::as_reference)
                .expect("catalog");
            let catalog = reloaded.get_dictionary(catalog_id).expect("catalog dict");
            let acro = resolve_dict(&reloaded, catalog.get(b"AcroForm").expect("acro"))
                .expect("acro dict");
            match acro.get(b"Fields").expect("fields") {
                Object::Array(items) => {
                    items.iter().filter_map(|i| i.as_reference().ok()).collect()
                }
                other => panic!("unexpected /Fields shape: {other:?}"),
            }
        };
        assert_eq!(planted.len(), 2, "planted fields: {planted:?}");
        set_acroform_entries(
            &src,
            &[
                (
                    "XFA",
                    Object::Array(vec![Object::string_literal("XFAPACKETSECRET")]),
                ),
                ("SigFlags", Object::Integer(3)),
                (
                    "CO",
                    Object::Array(planted.iter().map(|id| Object::Reference(*id)).collect()),
                ),
            ],
        );
        let out = temp_path("n10acro-out");
        let report = fill_form_with_report(&src, &out, &BTreeMap::new(), true)
            .expect("flatten with XFA acroform");
        assert_eq!(
            report.unflattenable,
            vec!["Survivor".to_string()],
            "N10: degenerate survivor must be reported: {report:?}"
        );
        let content = page_content_bytes(&out);
        assert!(
            content.windows(8).any(|w| w == b"Normal99"),
            "N10 control: normal field was not baked: {}",
            String::from_utf8_lossy(&content)
        );
        let out_bytes = std::fs::read(&out).expect("read output");
        assert!(
            !out_bytes.windows(15).any(|w| w == b"XFAPACKETSECRET"),
            "N10: XFA dataset left in the retained AcroForm"
        );
        let flat = Document::load(&out).expect("reload flattened");
        let catalog_id = flat
            .trailer
            .get(b"Root")
            .and_then(Object::as_reference)
            .expect("catalog");
        let catalog = flat.get_dictionary(catalog_id).expect("catalog dict");
        let acro = resolve_dict(&flat, catalog.get(b"AcroForm").expect("retained AcroForm"))
            .expect("acro dict");
        assert!(
            acro.get(b"XFA").is_err(),
            "N10: /XFA must be removed: {acro:?}"
        );
        assert!(
            acro.get(b"SigFlags").is_err(),
            "N10: /SigFlags must be removed: {acro:?}"
        );
        let co = acro
            .get(b"CO")
            .expect("N10: /CO must be retained (filtered)");
        let co_items: Vec<Object> = match co {
            Object::Array(items) => items.clone(),
            Object::Reference(id) => match flat.get_object(*id) {
                Ok(Object::Array(items)) => items.clone(),
                other => panic!("N10: unexpected /CO shape: {other:?}"),
            },
            other => panic!("N10: unexpected /CO shape: {other:?}"),
        };
        assert_eq!(
            co_items.len(),
            1,
            "N10: /CO must keep only the survivor: {co_items:?}"
        );
        let survivor_ref = co_items[0].as_reference().expect("CO entry ref");
        let survivor_dict = flat.get_dictionary(survivor_ref).expect("CO survivor dict");
        assert_eq!(
            dict_get_text(&flat, survivor_dict, b"T").as_deref(),
            Some("Survivor"),
            "N10: remaining /CO entry must be the survivor field"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn p3_indirect_kids_widget_is_found_and_baked() {
        // P3: an indirect /Kids array must resolve so the widget is
        // found (a widget-less misread would silently skip the value).
        let mut doc = Document::with_version("1.7");
        let content_id = crate::add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"BT /F1 11 Tf 72 700 Td (PageHead) Tj ET\n".to_vec(),
        );
        let mut widget = Dictionary::new();
        widget.set("Type", Object::Name(b"Annot".to_vec()));
        widget.set("Subtype", Object::Name(b"Widget".to_vec()));
        widget.set("Rect", rect(72.0, 620.0, 300.0, 640.0));
        let widget_id = doc.add_object(Object::Dictionary(widget));
        let kids_id = doc.add_object(Object::Array(vec![Object::Reference(widget_id)]));
        let mut field = Dictionary::new();
        field.set("FT", Object::Name(b"Tx".to_vec()));
        field.set("T", Object::string_literal("IndirectKids"));
        field.set("V", Object::string_literal("KeepMe99"));
        field.set("DA", Object::string_literal("/Helv 12 Tf 0 g"));
        field.set("Kids", Object::Reference(kids_id));
        let field_id = doc.add_object(Object::Dictionary(field));
        if let Ok(Object::Dictionary(d)) = doc.get_object_mut(widget_id) {
            d.set("Parent", Object::Reference(field_id));
        }
        let src = finish_doc(
            &mut doc,
            "p3indkids",
            vec![widget_id],
            vec![field_id],
            content_id,
            None,
        );
        let out = temp_path("p3indkids-out");
        let report = fill_form_with_report(&src, &out, &BTreeMap::new(), true)
            .expect("flatten indirect kids");
        assert!(
            report.unflattenable.is_empty() && report.hidden_skipped.is_empty(),
            "P3 indirect kids: {report:?}"
        );
        let content = page_content_bytes(&out);
        assert!(
            content.windows(8).any(|w| w == b"KeepMe99"),
            "P3: widget behind indirect /Kids not found/baked: {}",
            String::from_utf8_lossy(&content)
        );
        assert!(
            list_fields(&out).expect("list").is_empty(),
            "P3: field must be flattened away"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn p3_radio_case_only_exports_exact_match_wins() {
        // P3: radio exports differing only by case (`a` vs `A`) — the
        // exact-case match must win over the first case-insensitive hit.
        let mut doc = Document::with_version("1.7");
        let content_id = crate::add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"BT /F1 11 Tf 72 700 Td (CaseRadio) Tj ET\n".to_vec(),
        );
        let off_id = crate::add_stream_object(&mut doc, Dictionary::new(), Vec::new());
        let make_widget = |doc: &mut Document, export: &str, y: f32| {
            let on_id = crate::add_stream_object(
                doc,
                Dictionary::new(),
                format!("mark-{export}\n").into_bytes(),
            );
            let mut dict = Dictionary::new();
            dict.set("Type", Object::Name(b"Annot".to_vec()));
            dict.set("Subtype", Object::Name(b"Widget".to_vec()));
            dict.set("Rect", rect(72.0, y, 92.0, y + 20.0));
            dict.set("AS", Object::Name(b"Off".to_vec()));
            let mut normal = Dictionary::new();
            normal.set(export.as_bytes(), Object::Reference(on_id));
            normal.set(b"Off", Object::Reference(off_id));
            let mut ap = Dictionary::new();
            ap.set("N", Object::Dictionary(normal));
            dict.set("AP", Object::Dictionary(ap));
            doc.add_object(Object::Dictionary(dict))
        };
        let lower_id = make_widget(&mut doc, "a", 590.0);
        let upper_id = make_widget(&mut doc, "A", 620.0);
        let mut field = Dictionary::new();
        field.set("FT", Object::Name(b"Btn".to_vec()));
        field.set("Ff", Object::Integer(1 << 15));
        field.set("T", Object::string_literal("CaseChoice"));
        field.set("V", Object::Name(b"Off".to_vec()));
        field.set(
            "Kids",
            Object::Array(vec![
                Object::Reference(lower_id),
                Object::Reference(upper_id),
            ]),
        );
        let field_id = doc.add_object(Object::Dictionary(field));
        for w in [lower_id, upper_id] {
            if let Ok(Object::Dictionary(d)) = doc.get_object_mut(w) {
                d.set("Parent", Object::Reference(field_id));
            }
        }
        let src = finish_doc(
            &mut doc,
            "p3radiocase",
            vec![lower_id, upper_id],
            vec![field_id],
            content_id,
            None,
        );
        for (given, on_id, off_id, on_name) in [
            ("A", upper_id, lower_id, "A"),
            ("a", lower_id, upper_id, "a"),
        ] {
            let out = temp_path(&format!("p3radiocase-{given}"));
            let mut values = BTreeMap::new();
            values.insert(
                "CaseChoice".to_string(),
                FieldValue::Text(given.to_string()),
            );
            fill_form(&src, &out, &values, false)
                .unwrap_or_else(|e| panic!("P3: filling {given} must succeed: {e}"));
            let reloaded = Document::load(&out).expect("reload case radio fill");
            let field_dict = reloaded.get_dictionary(field_id).expect("field dict");
            assert_eq!(
                dict_get_name(field_dict, b"V").as_deref(),
                Some(on_name.as_bytes()),
                "P3: /V must be the exact-case export {on_name}"
            );
            assert_eq!(
                widget_as(&reloaded, on_id),
                on_name,
                "P3: exact widget AS on"
            );
            assert_eq!(
                widget_as(&reloaded, off_id),
                "Off",
                "P3: other widget AS off"
            );
            let _ = std::fs::remove_file(&out);
        }
        let _ = std::fs::remove_file(&src);
    }

    #[test]
    fn p3_kept_radio_missing_as_is_not_rewritten_to_off() {
        // P3: a kept (unflattenable) multi-widget radio whose widgets
        // have no /AS must not gain /AS /Off from appearance generation.
        let mut doc = Document::with_version("1.7");
        let content_id = crate::add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"BT /F1 11 Tf 72 700 Td (KeptRadio) Tj ET\n".to_vec(),
        );
        let mut widgets = Vec::new();
        for y in [590.0f32, 620.0] {
            let mut dict = Dictionary::new();
            dict.set("Type", Object::Name(b"Annot".to_vec()));
            dict.set("Subtype", Object::Name(b"Widget".to_vec()));
            dict.set("Rect", rect(72.0, y, 92.0, y + 20.0));
            widgets.push(doc.add_object(Object::Dictionary(dict)));
        }
        let mut field = Dictionary::new();
        field.set("FT", Object::Name(b"Btn".to_vec()));
        field.set("Ff", Object::Integer(1 << 15));
        field.set("T", Object::string_literal("KeptChoice"));
        field.set("V", Object::Name(b"Yes".to_vec()));
        field.set(
            "Kids",
            Object::Array(
                widgets
                    .iter()
                    .map(|id| Object::Reference(*id))
                    .collect::<Vec<_>>(),
            ),
        );
        let field_id = doc.add_object(Object::Dictionary(field));
        for w in &widgets {
            if let Ok(Object::Dictionary(d)) = doc.get_object_mut(*w) {
                d.set("Parent", Object::Reference(field_id));
            }
        }
        let src = finish_doc(
            &mut doc,
            "p3keptas",
            widgets.clone(),
            vec![field_id],
            content_id,
            None,
        );
        let out = temp_path("p3keptas-out");
        let report =
            fill_form_with_report(&src, &out, &BTreeMap::new(), true).expect("flatten kept radio");
        assert_eq!(
            report.unflattenable,
            vec!["KeptChoice".to_string()],
            "P3 kept AS: multi-widget radio must be kept + reported: {report:?}"
        );
        let reloaded = Document::load(&out).expect("reload kept radio");
        for w in &widgets {
            let dict = reloaded.get_dictionary(*w).expect("kept widget dict");
            assert!(
                dict.get(b"AS").is_err(),
                "P3: kept widget /AS must not be rewritten (was missing): {dict:?}"
            );
        }
        let fields = list_fields(&out).expect("list kept radio");
        assert_eq!(
            fields.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(),
            vec!["KeptChoice"],
            "P3: kept radio field must survive: {fields:?}"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    // ---- 0.4.8 fix B (opus-review-047 §3/§4): N1–N6, N15, weak pins ----

    fn all_stream_text(path: &Path) -> String {
        let doc = Document::load(path).expect("reload scan");
        let mut out = String::new();
        for obj in doc.objects.values() {
            if let Object::Stream(stream) = obj {
                let bytes = stream
                    .decompressed_content()
                    .unwrap_or_else(|_| stream.content.clone());
                out.push_str(&String::from_utf8_lossy(&bytes));
                out.push('\n');
            }
        }
        out
    }

    #[test]
    fn n1_crafted_inline_image_appearance_flattens_without_panic_048b() {
        // N1: a visible widget whose /AP /N is a colour-space-less
        // inline image (`BI … ID x EI`) must not panic flatten
        // (lopdf unwraps the missing colour space on decode).
        // Chosen semantics: an undecodable appearance is treated as
        // drawable and baked as-is (the v0.4.6 behaviour), never a crash.
        let (src, _id) = single_text_fixture(
            "n1craftedbi",
            "CraftedBI",
            "Tx",
            Object::string_literal(""),
            Some(b"BI /W 1 /H 1 /BPC 8 ID x EI"),
            (72.0, 620.0, 300.0, 640.0),
            &[],
        );
        let out = temp_path("n1craftedbi-out");
        let report =
            fill_form_with_report(&src, &out, &BTreeMap::new(), true).expect("flatten crafted BI");
        assert!(
            report.unflattenable.is_empty() && report.hidden_skipped.is_empty(),
            "N1: crafted BI field must flatten cleanly: {report:?}"
        );
        assert!(
            list_fields(&out).expect("list").is_empty(),
            "N1: crafted BI field must be flattened away"
        );
        let content = page_content_bytes(&out);
        assert!(
            String::from_utf8_lossy(&content).contains("RZPDELFlat"),
            "N1: undecodable appearance must be baked as a Form XObject: {}",
            String::from_utf8_lossy(&content)
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn n2_non_winansi_value_with_good_appearance_is_flattened_048b() {
        // Repro A: /V outside WinAnsi (東京) with a correct existing
        // appearance (embedded-font text) must bake the appearance.
        let (src, _id) = single_text_fixture(
            "n2tokyoap",
            "TokyoField",
            "Tx",
            encode_pdf_text("東京"),
            Some(b"BT /Helv 12 Tf 4 6 Td (TokyoAP99) Tj ET\n"),
            (72.0, 620.0, 300.0, 640.0),
            &[],
        );
        let out = temp_path("n2tokyoap-out");
        let report =
            fill_form_with_report(&src, &out, &BTreeMap::new(), true).expect("flatten Tokyo AP");
        assert!(
            report.unflattenable.is_empty(),
            "N2A: valued field with a good existing AP must flatten: {report:?}"
        );
        assert!(
            list_fields(&out).expect("list").is_empty(),
            "N2A: field must be flattened away"
        );
        assert!(
            page_content_bytes(&out)
                .windows(9)
                .any(|w| w == b"TokyoAP99"),
            "N2A: existing appearance text was not baked"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);

        // Repro B: English text with a curly quote / em dash stored as
        // PDFDocEncoding bytes 0x80–0x9F (0x8D/0x8E quotes, 0x84 dash),
        // no /AP: must decode properly, re-encode to WinAnsi, generate
        // and bake — not be refused as non-WinAnsi.
        let (src, _id) = single_text_fixture(
            "n2pdfdoc",
            "PdfDocField",
            "Tx",
            Object::String(
                vec![0x8D, b'H', b'i', 0x8E, 0x84],
                lopdf::StringFormat::Literal,
            ),
            None,
            (72.0, 620.0, 300.0, 640.0),
            &[],
        );
        let out = temp_path("n2pdfdoc-out");
        let report =
            fill_form_with_report(&src, &out, &BTreeMap::new(), true).expect("flatten PDFDoc /V");
        assert!(
            report.unflattenable.is_empty(),
            "N2B: PDFDoc-encoded value must flatten: {report:?}"
        );
        assert!(
            list_fields(&out).expect("list").is_empty(),
            "N2B: field must be flattened away"
        );
        let content = page_content_bytes(&out);
        assert!(
            content.windows(6).any(|w| w == b"\\223Hi"),
            "N2B: curly quote must re-encode as WinAnsi 0x93 (\\223Hi): {}",
            String::from_utf8_lossy(&content)
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);

        // Repro C: a checkbox whose export name is not WinAnsi draws no
        // text; with a drawable /AP it must flatten like any button.
        let mut doc = Document::with_version("1.7");
        let content_id = crate::add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"BT /F1 11 Tf 72 700 Td (PageHead) Tj ET\n".to_vec(),
        );
        let export = "東京".as_bytes().to_vec();
        let ap = ap_with_bbox_matrix(&mut doc, "BtnMark99", [0, 0, 20, 20], None);
        let btn_id = merged_widget(
            &mut doc,
            "Btn",
            "ExoticBtn",
            Object::Name(export.clone()),
            (72.0, 590.0, 92.0, 610.0),
            &[("AS", Object::Name(export)), ("AP", ap)],
        );
        let src = finish_doc(
            &mut doc,
            "n2btnap",
            vec![btn_id],
            vec![btn_id],
            content_id,
            None,
        );
        let out = temp_path("n2btnap-out");
        let report =
            fill_form_with_report(&src, &out, &BTreeMap::new(), true).expect("flatten exotic btn");
        assert!(
            report.unflattenable.is_empty(),
            "N2C: button with non-WinAnsi export + good AP must flatten: {report:?}"
        );
        assert!(
            list_fields(&out).expect("list").is_empty(),
            "N2C: button field must be flattened away"
        );
        assert!(
            page_content_bytes(&out)
                .windows(9)
                .any(|w| w == b"BtnMark99"),
            "N2C: button appearance was not baked"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn n3_decoration_only_appearance_for_valued_text_is_regenerated_048b() {
        // N3: an appearance painting only decoration (fill rect, or an
        // empty Tj) shows no value; for a VALUED text field it must be
        // regenerated from /V instead of baking an empty box.
        for (label, ap_bytes) in [
            ("decor", &b"q 0.9 g 0 0 200 20 re f Q /Tx BMC EMC\n"[..]),
            ("emptytj", &b"BT /Helv 12 Tf 4 6 Td () Tj ET\n"[..]),
        ] {
            let (src, _id) = single_text_fixture(
                &format!("n3value{label}"),
                "DecorField",
                "Tx",
                Object::string_literal("KeepMe99"),
                Some(ap_bytes),
                (72.0, 620.0, 300.0, 640.0),
                &[],
            );
            let out = temp_path(&format!("n3value{label}-out"));
            let report =
                fill_form_with_report(&src, &out, &BTreeMap::new(), true).expect("flatten decor");
            assert!(
                report.unflattenable.is_empty(),
                "N3 {label}: valued field must be regenerated, not kept: {report:?}"
            );
            assert!(
                list_fields(&out).expect("list").is_empty(),
                "N3 {label}: field must be flattened away"
            );
            assert!(
                page_content_bytes(&out)
                    .windows(8)
                    .any(|w| w == b"KeepMe99"),
                "N3 {label}: value lost behind a decoration-only AP"
            );
            let _ = std::fs::remove_file(&src);
            let _ = std::fs::remove_file(&out);
        }
        // Rule stated in the PR body: decoration-only streams stay
        // acceptable for UNVALUED widgets (nothing to show is lost).
        let (src, _id) = single_text_fixture(
            "n3unvalueddecor",
            "EmptyDecor",
            "Tx",
            Object::string_literal(""),
            Some(b"q 0.9 g 0 0 200 20 re f Q\n"),
            (72.0, 620.0, 300.0, 640.0),
            &[],
        );
        let out = temp_path("n3unvalueddecor-out");
        let report =
            fill_form_with_report(&src, &out, &BTreeMap::new(), true).expect("flatten unvalued");
        assert!(
            report.unflattenable.is_empty(),
            "N3 unvalued: decoration-only AP must still bake: {report:?}"
        );
        assert!(
            list_fields(&out).expect("list").is_empty(),
            "N3 unvalued: field must be flattened away"
        );
        assert!(
            String::from_utf8_lossy(&page_content_bytes(&out)).contains("RZPDELFlat"),
            "N3 unvalued: decoration appearance must be baked"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn n4_empty_utf16_and_invisible_signature_are_not_valued_048b() {
        // Repro A: /V <FEFF> (empty UTF-16BE) with no /AP shows nothing;
        // it must not be kept + reported as valued.
        let (src, _id) = single_text_fixture(
            "n4emptyutf16",
            "EmptyUtf16",
            "Tx",
            Object::String(vec![0xFE, 0xFF], lopdf::StringFormat::Hexadecimal),
            None,
            (72.0, 620.0, 300.0, 640.0),
            &[],
        );
        let out = temp_path("n4emptyutf16-out");
        let report =
            fill_form_with_report(&src, &out, &BTreeMap::new(), true).expect("flatten <FEFF>");
        assert!(
            report.unflattenable.is_empty() && report.hidden_skipped.is_empty(),
            "N4A: empty UTF-16 /V must not be reported: {report:?}"
        );
        assert!(
            list_fields(&out).expect("list").is_empty(),
            "N4A: empty-valued field must be flattened away"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);

        // Repro B: an invisible signature field (/Rect all zero, /V a
        // signature dictionary). Sig fields are excluded from the
        // display-value test: the widget is detached (its zero rect
        // can bake nothing) and never reported as unflattenable, so
        // no signature survives in a retained /AcroForm.
        let mut doc = Document::with_version("1.7");
        let content_id = crate::add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"BT /F1 11 Tf 72 700 Td (PageHead) Tj ET\n".to_vec(),
        );
        let mut sig = Dictionary::new();
        sig.set("Type", Object::Name(b"Sig".to_vec()));
        sig.set("Filter", Object::Name(b"Adobe.PPKLS".to_vec()));
        sig.set("ByteRange", Object::Array(vec![Object::Integer(0)]));
        let sig_id = merged_widget(
            &mut doc,
            "Sig",
            "SigField",
            Object::Dictionary(sig),
            (0.0, 0.0, 0.0, 0.0),
            &[],
        );
        let ctrl_ap = ap_with_bbox_matrix(&mut doc, "Control99", [0, 0, 200, 20], None);
        let ctrl_id = merged_widget(
            &mut doc,
            "Tx",
            "Control",
            Object::string_literal("Control99"),
            (72.0, 580.0, 300.0, 600.0),
            &[("AP", ctrl_ap)],
        );
        let src = finish_doc(
            &mut doc,
            "n4sig",
            vec![sig_id, ctrl_id],
            vec![sig_id, ctrl_id],
            content_id,
            None,
        );
        let out = temp_path("n4sig-out");
        let report =
            fill_form_with_report(&src, &out, &BTreeMap::new(), true).expect("flatten sig");
        assert!(
            report.unflattenable.is_empty(),
            "N4B: invisible signature must not be reported unflattenable: {report:?}"
        );
        assert!(
            list_fields(&out).expect("list").is_empty(),
            "N4B: signature and control must both leave the field tree"
        );
        assert!(
            page_content_bytes(&out)
                .windows(9)
                .any(|w| w == b"Control99"),
            "N4B control: sibling was not baked (flatten did not run)"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn n5_need_appearances_exempts_multiline_comb_and_clears_empty_048b() {
        // Repro A1: multi-line VALUE (newline) whose correct multi-line
        // /AP must not be force-regenerated into one clipped line.
        let (src, _id) = single_text_fixture(
            "n5multilineval",
            "MultiLineVal",
            "Tx",
            Object::string_literal("LineOne99\nLineTwo99"),
            Some(b"BT /Helv 12 Tf 4 30 Td (LineOne99) Tj ET BT /Helv 12 Tf 4 10 Td (LineTwo99) Tj ET\n"),
            (72.0, 620.0, 300.0, 640.0),
            &[],
        );
        set_acroform_entries(&src, &[("NeedAppearances", Object::Boolean(true))]);
        let out = temp_path("n5multilineval-out");
        let report =
            fill_form_with_report(&src, &out, &BTreeMap::new(), true).expect("flatten multiline");
        assert!(report.unflattenable.is_empty(), "N5A1: {report:?}");
        let all = all_stream_text(&out);
        assert!(
            all.contains("(LineOne99)") && all.contains("(LineTwo99)"),
            "N5A1: original multi-line AP must be kept: {all}"
        );
        assert!(
            !all.contains("(LineOne99 LineTwo99)"),
            "N5A1: newline must not be flattened into one regenerated line: {all}"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);

        // Repro A2: multiline FLAG (Ff bit 13 = 4096) exempts a good AP
        // even when the current value is single-line.
        let (src, _id) = single_text_fixture(
            "n5multilineflag",
            "MultiLineFlag",
            "Tx",
            Object::string_literal("Alpha99"),
            Some(b"BT /Helv 12 Tf 4 6 Td (OrigAlpha99) Tj ET\n"),
            (72.0, 620.0, 300.0, 640.0),
            &[("Ff", Object::Integer(4096))],
        );
        set_acroform_entries(&src, &[("NeedAppearances", Object::Boolean(true))]);
        let out = temp_path("n5multilineflag-out");
        let report =
            fill_form_with_report(&src, &out, &BTreeMap::new(), true).expect("flatten ml flag");
        assert!(report.unflattenable.is_empty(), "N5A2: {report:?}");
        let all = all_stream_text(&out);
        assert!(
            all.contains("(OrigAlpha99)"),
            "N5A2: multiline field's good AP must be kept under /NeedAppearances: {all}"
        );
        assert!(
            !all.contains("(Alpha99)"),
            "N5A2: appearance must not be regenerated for a multiline field: {all}"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);

        // Repro A3: comb FLAG (Ff bit 25 = 1<<24) exempts a good AP.
        let (src, _id) = single_text_fixture(
            "n5combflag",
            "CombFlag",
            "Tx",
            Object::string_literal("ABC12399"),
            Some(b"BT /Helv 12 Tf 4 6 Td (A B C 1 2 3 9 9) Tj ET\n"),
            (72.0, 620.0, 300.0, 640.0),
            &[("Ff", Object::Integer(1 << 24))],
        );
        set_acroform_entries(&src, &[("NeedAppearances", Object::Boolean(true))]);
        let out = temp_path("n5combflag-out");
        let report =
            fill_form_with_report(&src, &out, &BTreeMap::new(), true).expect("flatten comb");
        assert!(report.unflattenable.is_empty(), "N5A3: {report:?}");
        let all = all_stream_text(&out);
        assert!(
            all.contains("(A B C 1 2 3 9 9)"),
            "N5A3: comb field's spaced AP must be kept under /NeedAppearances: {all}"
        );
        assert!(
            !all.contains("(ABC12399)"),
            "N5A3: appearance must not be regenerated unspaced for a comb field: {all}"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);

        // Repro B: /V () with a stale /AP drawing OLD, under
        // /NeedAppearances: "draw nothing" — the stale text must not bake.
        let (src, _id) = single_text_fixture(
            "n5emptystale",
            "EmptyStale",
            "Tx",
            Object::string_literal(""),
            Some(b"BT /Helv 12 Tf 4 6 Td (OLDStale99) Tj ET\n"),
            (72.0, 620.0, 300.0, 640.0),
            &[],
        );
        set_acroform_entries(&src, &[("NeedAppearances", Object::Boolean(true))]);
        let out = temp_path("n5emptystale-out");
        let report =
            fill_form_with_report(&src, &out, &BTreeMap::new(), true).expect("flatten empty");
        assert!(
            report.unflattenable.is_empty(),
            "N5B: empty value must not be reported: {report:?}"
        );
        assert!(
            list_fields(&out).expect("list").is_empty(),
            "N5B: empty-valued field must be flattened away"
        );
        assert!(
            !all_stream_text(&out).contains("OLDStale99"),
            "N5B: stale appearance baked despite empty /V under /NeedAppearances"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn n6_indirect_filter_appearance_is_baked_048b() {
        // N6: an appearance whose /Filter is an INDIRECT reference
        // (12 0 R) must be resolved before judging whether it paints;
        // the (pushbutton) widget must bake its Form XObject, not be
        // detached silently. Both Flate and ASCIIHex variants.
        for (label, filter_name) in [
            ("flate", &b"FlateDecode"[..]),
            ("asciihex", &b"ASCIIHexDecode"[..]),
        ] {
            let mut doc = Document::with_version("1.7");
            let content_id = crate::add_stream_object(
                &mut doc,
                Dictionary::new(),
                b"BT /F1 11 Tf 72 700 Td (PageHead) Tj ET\n".to_vec(),
            );
            let filter_id = doc.add_object(Object::Name(filter_name.to_vec()));
            // The ASCIIHex plain is chosen so its hex coding parses
            // (lopdf lenient decode) as the single non-painting
            // operator `A`: judged from raw bytes it looks drawless,
            // only the resolved decode shows the `re f` painting.
            let plain: &[u8] = if filter_name == b"FlateDecode" {
                b"BT /Helv 12 Tf 4 6 Td (Caption99) Tj ET\n"
            } else {
                b"%\n0 0 200 20 re f\n"
            };
            let coded: Vec<u8> = if filter_name == b"FlateDecode" {
                // Really compress (lopdf's Stream::compress no-ops
                // when the saving is under its 19-byte margin).
                use std::io::Write;
                let mut encoder =
                    flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
                encoder.write_all(plain).expect("compress AP fixture");
                encoder.finish().expect("finish AP fixture")
            } else {
                let mut hex: Vec<u8> = plain
                    .iter()
                    .flat_map(|b| format!("{b:02X}").into_bytes())
                    .collect();
                hex.push(b'>');
                hex
            };
            let mut ap_dict = Dictionary::new();
            ap_dict.set("Filter", Object::Reference(filter_id));
            let ap_id = doc.add_object(Object::Stream(lopdf::Stream::new(ap_dict, coded)));
            let mut ap = Dictionary::new();
            ap.set("N", Object::Reference(ap_id));
            let widget_id = merged_widget(
                &mut doc,
                "Btn",
                "Pushy",
                Object::Name(b"Off".to_vec()),
                (72.0, 620.0, 300.0, 640.0),
                &[
                    ("Ff", Object::Integer(1 << 16)),
                    ("AP", Object::Dictionary(ap)),
                ],
            );
            let src = finish_doc(
                &mut doc,
                &format!("n6indirect{label}"),
                vec![widget_id],
                vec![widget_id],
                content_id,
                None,
            );
            let out = temp_path(&format!("n6indirect{label}-out"));
            let report = fill_form_with_report(&src, &out, &BTreeMap::new(), true)
                .expect("flatten indirect-filter AP");
            assert!(report.unflattenable.is_empty(), "N6 {label}: {report:?}");
            assert!(
                list_fields(&out).expect("list").is_empty(),
                "N6 {label}: pushbutton field must be flattened away"
            );
            let page = String::from_utf8_lossy(&page_content_bytes(&out)).into_owned();
            assert!(
                page.contains("/RZPDELFlat1 Do"),
                "N6 {label}: indirect-filter appearance must be baked, not detached: {page}"
            );
            let _ = std::fs::remove_file(&src);
            let _ = std::fs::remove_file(&out);
        }
    }

    #[test]
    fn n15_clean_field_tree_with_self_kids_terminates_048b() {
        // N15: field X with /Kids [X X] plus a kept sibling reached
        // exponential recursion pre-fix (depth cap only, no visited
        // set). This test hangs pre-fix; post-fix it returns at once
        // with each id kept exactly once.
        let mut doc = Document::with_version("1.7");
        let x_id = doc.add_object(Object::Dictionary(Dictionary::new()));
        let y_id = doc.add_object(Object::Dictionary(Dictionary::new()));
        if let Ok(Object::Dictionary(dict)) = doc.get_object_mut(x_id) {
            dict.set(
                "Kids",
                Object::Array(vec![Object::Reference(x_id), Object::Reference(x_id)]),
            );
        }
        let kept = clean_field_tree(
            &mut doc,
            vec![x_id, y_id],
            &HashSet::new(),
            &HashSet::new(),
            0,
            &mut HashSet::new(),
            &mut HashSet::new(),
        );
        assert_eq!(
            kept,
            vec![x_id, y_id],
            "N15: cyclic /Kids must terminate, each kept field once"
        );
    }

    #[test]
    fn n9_password_with_drawable_ap_is_still_kept_048b() {
        // Both-sides pin (§4): a password field WITH a drawable /AP is
        // still kept + reported (never baked), even though its
        // appearance could be drawn.
        let (src, _id) = single_text_fixture(
            "n9pwdrawable",
            "PwDrawable",
            "Tx",
            Object::string_literal("Secret99"),
            Some(b"BT /Helv 12 Tf 4 6 Td (Secret99) Tj ET\n"),
            (72.0, 620.0, 300.0, 640.0),
            &[("Ff", Object::Integer(8192))],
        );
        let out = temp_path("n9pwdrawable-out");
        let report =
            fill_form_with_report(&src, &out, &BTreeMap::new(), true).expect("flatten password");
        assert_eq!(
            report.unflattenable,
            vec!["PwDrawable".to_string()],
            "N9 drawable-AP: password must be kept + reported: {report:?}"
        );
        assert_eq!(
            list_fields(&out)
                .expect("list kept")
                .iter()
                .map(|f| f.name.as_str())
                .collect::<Vec<_>>(),
            vec!["PwDrawable"],
            "N9 drawable-AP: password field must survive live"
        );
        let page = String::from_utf8_lossy(&page_content_bytes(&out)).into_owned();
        assert!(
            !page.contains("RZPDELFlat"),
            "N9 drawable-AP: password appearance must not be baked onto the page: {page}"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    // ---- 0.4.9 fix A (opus-review-048 §2): N1, N2, N3, N4, N8, N13, N14, N15 ----

    #[test]
    fn n1_049_fill_and_flatten_non_winansi_is_kept_not_baked() {
        // N1 regression: fill (apply_value generates a `?`-baked AP via
        // winansi_bytes) + flatten in ONE call must keep + report the
        // field, never bake `??` and discard the original.
        let (src, _id) = single_text_fixture(
            "n1fillflat",
            "FillName",
            "Tx",
            Object::string_literal(""),
            None,
            (72.0, 620.0, 300.0, 640.0),
            &[],
        );
        let mut values = BTreeMap::new();
        values.insert("FillName".to_string(), FieldValue::Text("東京".to_string()));
        let out = temp_path("n1fillflat-out");
        let report =
            fill_form_with_report(&src, &out, &values, true).expect("fill+flatten non-WinAnsi");
        assert_eq!(
            report.unflattenable,
            vec!["FillName".to_string()],
            "N1-049: filled non-WinAnsi field must be kept + reported: {report:?}"
        );
        let fields = list_fields(&out).expect("list kept");
        assert_eq!(fields.len(), 1, "N1-049: field must survive: {fields:?}");
        assert_eq!(
            fields[0].value.as_deref(),
            Some("東京"),
            "N1-049: filled value must survive: {fields:?}"
        );
        let all = all_stream_text(&out);
        assert!(
            !all.contains("(??)"),
            "N1-049: value must not be baked as ??: {all}"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn n2_049_need_appearances_refused_regeneration_keeps_valued_and_blanks_unvalued() {
        // Repro A: flag set, /V = 東京 (regeneration refused), stale AP
        // showing OLD99 -> keep + report, never bake OLD99.
        let (src, _id) = single_text_fixture(
            "n2refuseda",
            "RefusedA",
            "Tx",
            encode_pdf_text("東京"),
            Some(b"BT /Helv 12 Tf 4 6 Td (OLD99) Tj ET\n"),
            (72.0, 620.0, 300.0, 640.0),
            &[],
        );
        set_acroform_entries(&src, &[("NeedAppearances", Object::Boolean(true))]);
        let out = temp_path("n2refuseda-out");
        let report =
            fill_form_with_report(&src, &out, &BTreeMap::new(), true).expect("flatten refused A");
        assert_eq!(
            report.unflattenable,
            vec!["RefusedA".to_string()],
            "N2A-049: valued refused field must be kept + reported: {report:?}"
        );
        let page = String::from_utf8_lossy(&page_content_bytes(&out)).into_owned();
        assert!(
            !page.contains("OLD99") && !page.contains("RZPDELFlat"),
            "N2A-049: stale AP must not be baked: {page}"
        );
        let fields = list_fields(&out).expect("list kept A");
        assert_eq!(fields.len(), 1, "N2A-049: field must survive: {fields:?}");
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);

        // Repro B1: array /V (field_value None, but valued) with stale
        // AP under the flag -> keep + report, never bake OLD99.
        let (src, _id) = single_text_fixture(
            "n2refusedb1",
            "RefusedB1",
            "Tx",
            Object::Array(vec![Object::string_literal("ArrVal99")]),
            Some(b"BT /Helv 12 Tf 4 6 Td (OLD99) Tj ET\n"),
            (72.0, 620.0, 300.0, 640.0),
            &[],
        );
        set_acroform_entries(&src, &[("NeedAppearances", Object::Boolean(true))]);
        let out = temp_path("n2refusedb1-out");
        let report =
            fill_form_with_report(&src, &out, &BTreeMap::new(), true).expect("flatten refused B1");
        assert_eq!(
            report.unflattenable,
            vec!["RefusedB1".to_string()],
            "N2B1-049: array-valued refused field must be kept + reported: {report:?}"
        );
        let page = String::from_utf8_lossy(&page_content_bytes(&out)).into_owned();
        assert!(
            !page.contains("OLD99") && !page.contains("RZPDELFlat"),
            "N2B1-049: stale AP must not be baked: {page}"
        );
        assert!(
            all_stream_text(&out).contains("OLD99"),
            "N2B1-049: kept widget's /AP must be preserved, not blanked"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);

        // Repro B2: /V null (no value at all) with stale AP under the
        // flag -> draw nothing (blank), detach unreported.
        let (src, _id) = single_text_fixture(
            "n2refusedb2",
            "RefusedB2",
            "Tx",
            Object::Null,
            Some(b"BT /Helv 12 Tf 4 6 Td (OLD99) Tj ET\n"),
            (72.0, 620.0, 300.0, 640.0),
            &[],
        );
        set_acroform_entries(&src, &[("NeedAppearances", Object::Boolean(true))]);
        let out = temp_path("n2refusedb2-out");
        let report =
            fill_form_with_report(&src, &out, &BTreeMap::new(), true).expect("flatten refused B2");
        assert!(
            report.unflattenable.is_empty() && report.hidden_skipped.is_empty(),
            "N2B2-049: valueless field must not be reported: {report:?}"
        );
        assert!(
            list_fields(&out).expect("list B2").is_empty(),
            "N2B2-049: valueless field must be flattened away"
        );
        let page = String::from_utf8_lossy(&page_content_bytes(&out)).into_owned();
        assert!(
            !page.contains("OLD99"),
            "N2B2-049: stale AP must be blanked, not baked: {page}"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn n3_049_need_appearances_empty_value_keeps_border_appearance() {
        // N3: flag set, /V (), AP is only a border/background fill ->
        // the AP must be baked as-is, not replaced by an empty stream.
        let (src, _id) = single_text_fixture(
            "n3border",
            "BorderField",
            "Tx",
            Object::string_literal(""),
            Some(b"q 0.9 g 0 0 200 20 re f Q\n"),
            (72.0, 620.0, 300.0, 640.0),
            &[],
        );
        set_acroform_entries(&src, &[("NeedAppearances", Object::Boolean(true))]);
        let out = temp_path("n3border-out");
        let report =
            fill_form_with_report(&src, &out, &BTreeMap::new(), true).expect("flatten border");
        assert!(
            report.unflattenable.is_empty(),
            "N3-049: empty field must not be reported: {report:?}"
        );
        assert!(
            list_fields(&out).expect("list").is_empty(),
            "N3-049: empty field must be flattened away"
        );
        let page = String::from_utf8_lossy(&page_content_bytes(&out)).into_owned();
        assert!(
            page.contains("0 0 200 20 re f"),
            "N3-049: border/background AP must be baked, not erased: {page}"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn n4_049_nested_dangling_and_corrupt_filter_appearances_are_drawable() {
        // N4: nested [/Filter 12 0 R] -> [13 0 R], a dangling filter
        // reference, and corrupt Flate bytes are all UNDECODABLE
        // (= drawable, baked as-is), never judged from coded bytes.
        use std::io::Write;
        for label in ["nested", "dangling", "corrupt"] {
            let mut doc = Document::with_version("1.7");
            let content_id = crate::add_stream_object(
                &mut doc,
                Dictionary::new(),
                b"BT /F1 11 Tf 72 700 Td (PageHead) Tj ET\n".to_vec(),
            );
            let plain: &[u8] = b"BT /Helv 12 Tf 4 6 Td (Caption99) Tj ET\n";
            let coded: Vec<u8> = if label == "corrupt" {
                b"this is not zlib data at all 0123456789".to_vec()
            } else {
                let mut encoder =
                    flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
                encoder.write_all(plain).expect("compress AP fixture");
                encoder.finish().expect("finish AP fixture")
            };
            let mut ap_dict = Dictionary::new();
            match label {
                "nested" => {
                    let inner_id = doc.add_object(Object::Name(b"FlateDecode".to_vec()));
                    let outer_id = doc.add_object(Object::Array(vec![Object::Reference(inner_id)]));
                    ap_dict.set("Filter", Object::Reference(outer_id));
                }
                "dangling" => {
                    ap_dict.set("Filter", Object::Reference((9999, 0)));
                }
                _ => {
                    ap_dict.set("Filter", Object::Name(b"FlateDecode".to_vec()));
                }
            }
            let ap_id = doc.add_object(Object::Stream(lopdf::Stream::new(ap_dict, coded)));
            let mut ap = Dictionary::new();
            ap.set("N", Object::Reference(ap_id));
            let widget_id = merged_widget(
                &mut doc,
                "Btn",
                "Pushy",
                Object::Name(b"Off".to_vec()),
                (72.0, 620.0, 300.0, 640.0),
                &[
                    ("Ff", Object::Integer(1 << 16)),
                    ("AP", Object::Dictionary(ap)),
                ],
            );
            let src = finish_doc(
                &mut doc,
                &format!("n4filter{label}"),
                vec![widget_id],
                vec![widget_id],
                content_id,
                None,
            );
            let out = temp_path(&format!("n4filter{label}-out"));
            let report = fill_form_with_report(&src, &out, &BTreeMap::new(), true)
                .expect("flatten undecodable-filter AP");
            assert!(report.unflattenable.is_empty(), "N4 {label}: {report:?}");
            assert!(
                list_fields(&out).expect("list").is_empty(),
                "N4 {label}: pushbutton field must be flattened away"
            );
            let page = String::from_utf8_lossy(&page_content_bytes(&out)).into_owned();
            assert!(
                page.contains("/RZPDELFlat1 Do"),
                "N4 {label}: undecodable appearance must be baked, not detached: {page}"
            );
            let _ = std::fs::remove_file(&src);
            let _ = std::fs::remove_file(&out);
        }
    }

    #[test]
    fn n8_049_duplicate_fields_entries_drop_flattened_field() {
        // N8: /Fields [P P] where P drops because its only kid widget
        // was removed: the second P must not be kept via `visited`.
        let mut doc = Document::with_version("1.7");
        let w_id = doc.add_object(Object::Dictionary(Dictionary::new()));
        let p_id = doc.add_object(Object::Dictionary({
            let mut d = Dictionary::new();
            d.set("Kids", Object::Array(vec![Object::Reference(w_id)]));
            d
        }));
        let kept = clean_field_tree(
            &mut doc,
            vec![p_id, p_id],
            &HashSet::new(),
            &HashSet::from([w_id]),
            0,
            &mut HashSet::new(),
            &mut HashSet::new(),
        );
        assert!(
            kept.is_empty(),
            "N8-049: duplicate entry for a dropped field must stay dropped: {kept:?}"
        );
    }

    #[test]
    fn n13_049_whitespace_and_empty_xobject_do_not_show_value() {
        // ( ) Tj is whitespace-only: does not show the value, so a
        // valued field's AP is regenerated from /V.
        let (src, _id) = single_text_fixture(
            "n13ws",
            "WsField",
            "Tx",
            Object::string_literal("KeepMe99"),
            Some(b"BT /Helv 12 Tf 4 6 Td ( ) Tj ET\n"),
            (72.0, 620.0, 300.0, 640.0),
            &[],
        );
        let out = temp_path("n13ws-out");
        let report =
            fill_form_with_report(&src, &out, &BTreeMap::new(), true).expect("flatten ws Tj");
        assert!(report.unflattenable.is_empty(), "N13 ws: {report:?}");
        assert!(
            page_content_bytes(&out)
                .windows(8)
                .any(|w| w == b"KeepMe99"),
            "N13 ws: whitespace-only Tj must not satisfy shows-value; value lost"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);

        // Do of a missing XObject: does not show a value.
        let (src, _id) = single_text_fixture(
            "n13missingdo",
            "MissingDo",
            "Tx",
            Object::string_literal("KeepMe99"),
            Some(b"/Missing99 Do\n"),
            (72.0, 620.0, 300.0, 640.0),
            &[],
        );
        let out = temp_path("n13missingdo-out");
        let report =
            fill_form_with_report(&src, &out, &BTreeMap::new(), true).expect("flatten missing Do");
        assert!(
            report.unflattenable.is_empty(),
            "N13 missing-Do: {report:?}"
        );
        assert!(
            page_content_bytes(&out)
                .windows(8)
                .any(|w| w == b"KeepMe99"),
            "N13 missing-Do: Do of missing XObject must not satisfy shows-value"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);

        // Do of a border-only XObject, valued /V: regenerated.
        // Do of a text-showing XObject, different /V: baked as-is.
        for (label, inner_bytes, value, expect_inner, expect_value_baked) in [
            (
                "borderdo",
                &b"q 0 0 200 20 re f Q\n"[..],
                "KeepMe99",
                false,
                true,
            ),
            (
                "textdo",
                &b"BT /Helv 12 Tf 4 6 Td (InnerText99) Tj ET\n"[..],
                "OtherVal99",
                true,
                false,
            ),
        ] {
            let mut doc = Document::with_version("1.7");
            let content_id = crate::add_stream_object(
                &mut doc,
                Dictionary::new(),
                b"BT /F1 11 Tf 72 700 Td (PageHead) Tj ET\n".to_vec(),
            );
            let inner_id =
                crate::add_stream_object(&mut doc, Dictionary::new(), inner_bytes.to_vec());
            let mut xobjects = Dictionary::new();
            xobjects.set("Inner99", Object::Reference(inner_id));
            let mut resources = Dictionary::new();
            resources.set("XObject", Object::Dictionary(xobjects));
            let mut ap_dict = Dictionary::new();
            ap_dict.set("Resources", Object::Dictionary(resources));
            let ap_id = crate::add_stream_object(&mut doc, ap_dict, b"/Inner99 Do\n".to_vec());
            let mut ap = Dictionary::new();
            ap.set("N", Object::Reference(ap_id));
            let widget_id = merged_widget(
                &mut doc,
                "Tx",
                "DoField",
                Object::string_literal(value),
                (72.0, 620.0, 300.0, 640.0),
                &[
                    ("AP", Object::Dictionary(ap)),
                    ("DA", Object::string_literal("/Helv 12 Tf 0 g")),
                ],
            );
            let src = finish_doc(
                &mut doc,
                &format!("n13{label}"),
                vec![widget_id],
                vec![widget_id],
                content_id,
                None,
            );
            let out = temp_path(&format!("n13{label}-out"));
            let report =
                fill_form_with_report(&src, &out, &BTreeMap::new(), true).expect("flatten Do AP");
            assert!(report.unflattenable.is_empty(), "N13 {label}: {report:?}");
            assert!(
                list_fields(&out).expect("list").is_empty(),
                "N13 {label}: field must be flattened away"
            );
            let all = all_stream_text(&out);
            assert_eq!(
                all.contains("InnerText99"),
                expect_inner,
                "N13 {label}: inner text presence wrong: {all}"
            );
            assert_eq!(
                all.contains(&format!("({value})")),
                expect_value_baked,
                "N13 {label}: regenerated value presence wrong: {all}"
            );
            let _ = std::fs::remove_file(&src);
            let _ = std::fs::remove_file(&out);
        }
    }

    #[test]
    fn n14_049_huge_columns_predictor_appearance_is_undecodable_not_judged() {
        // N14 (acroform side): /Columns 5000 with a tiny coded stream:
        // lopdf would allocate row buffers from /Columns before reading
        // data. Validation before lopdf returns Err (undecodable =
        // drawable, baked as-is) instead of judging decoded bytes.
        // The inflated payload is one valid PNG row of 5000 zero bytes
        // (no painting), so pre-fix it decodes "successfully" to
        // drawless bytes and the pushbutton is detached silently.
        use std::io::Write;
        let mut doc = Document::with_version("1.7");
        let content_id = crate::add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"BT /F1 11 Tf 72 700 Td (PageHead) Tj ET\n".to_vec(),
        );
        let mut plain = vec![0u8; 5001];
        plain[0] = 0; // PNG filter type None, then 5000 zero row bytes.
        let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
        encoder.write_all(&plain).expect("compress AP fixture");
        let coded = encoder.finish().expect("finish AP fixture");
        assert!(
            coded.len() < 5000,
            "N14 fixture: coded stream must be far smaller than the predictor row"
        );
        let mut parms = Dictionary::new();
        parms.set("Predictor", Object::Integer(12));
        parms.set("Columns", Object::Integer(5000));
        let mut ap_dict = Dictionary::new();
        ap_dict.set("Filter", Object::Name(b"FlateDecode".to_vec()));
        ap_dict.set("DecodeParms", Object::Dictionary(parms));
        let ap_id = doc.add_object(Object::Stream(lopdf::Stream::new(ap_dict, coded)));
        let mut ap = Dictionary::new();
        ap.set("N", Object::Reference(ap_id));
        let widget_id = merged_widget(
            &mut doc,
            "Btn",
            "PushyCols",
            Object::Name(b"Off".to_vec()),
            (72.0, 620.0, 300.0, 640.0),
            &[
                ("Ff", Object::Integer(1 << 16)),
                ("AP", Object::Dictionary(ap)),
            ],
        );
        let src = finish_doc(
            &mut doc,
            "n14cols",
            vec![widget_id],
            vec![widget_id],
            content_id,
            None,
        );
        let out = temp_path("n14cols-out");
        let report = fill_form_with_report(&src, &out, &BTreeMap::new(), true)
            .expect("flatten predictor AP");
        assert!(report.unflattenable.is_empty(), "N14: {report:?}");
        let page = String::from_utf8_lossy(&page_content_bytes(&out)).into_owned();
        assert!(
            page.contains("/RZPDELFlat1 Do"),
            "N14: huge-/Columns appearance must be treated undecodable and baked, not judged: {page}"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    fn plant_catalog_perms(path: &Path) {
        let mut doc = Document::load(path).expect("reload plant perms");
        let catalog_id = doc
            .trailer
            .get(b"Root")
            .and_then(Object::as_reference)
            .expect("catalog id");
        let mdp_id = doc.add_object(Object::Dictionary(Dictionary::new()));
        let mut perms = Dictionary::new();
        perms.set("DocMDP", Object::Reference(mdp_id));
        doc.get_dictionary_mut(catalog_id)
            .expect("catalog")
            .set("Perms", Object::Dictionary(perms));
        doc.save(path).expect("save perms");
    }

    fn catalog_has_perms(path: &Path) -> bool {
        let doc = Document::load(path).expect("reload perms check");
        let catalog_id = doc
            .trailer
            .get(b"Root")
            .and_then(Object::as_reference)
            .expect("catalog id");
        doc.get_dictionary(catalog_id)
            .expect("catalog")
            .get(b"Perms")
            .is_ok()
    }

    #[test]
    fn n15_049_hidden_signature_not_reported_and_perms_dropped_with_last_signature() {
        // Hidden signature widget: detached, NOT listed in
        // hidden_skipped; /Perms dropped with the last signature.
        let mut doc = Document::with_version("1.7");
        let content_id = crate::add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"BT /F1 11 Tf 72 700 Td (PageHead) Tj ET\n".to_vec(),
        );
        let mut sig = Dictionary::new();
        sig.set("Type", Object::Name(b"Sig".to_vec()));
        sig.set("Filter", Object::Name(b"Adobe.PPKLS".to_vec()));
        let sig_id = merged_widget(
            &mut doc,
            "Sig",
            "SigField",
            Object::Dictionary(sig),
            (72.0, 620.0, 300.0, 640.0),
            &[("F", Object::Integer(32))],
        );
        let src = finish_doc(
            &mut doc,
            "n15hidesig",
            vec![sig_id],
            vec![sig_id],
            content_id,
            None,
        );
        plant_catalog_perms(&src);
        assert!(
            catalog_has_perms(&src),
            "N15 fixture: /Perms must be planted"
        );
        let out = temp_path("n15hidesig-out");
        let report =
            fill_form_with_report(&src, &out, &BTreeMap::new(), true).expect("flatten hidden sig");
        assert!(
            report.hidden_skipped.is_empty() && report.unflattenable.is_empty(),
            "N15: hidden signature must not be reported: {report:?}"
        );
        assert!(
            list_fields(&out).expect("list").is_empty(),
            "N15: signature field must be flattened away"
        );
        assert!(
            !catalog_has_perms(&out),
            "N15: /Perms must be dropped with the last signature"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);

        // Control: no signature field -> /Perms preserved.
        let (src, _id) = single_text_fixture(
            "n15permsctl",
            "PermsControl",
            "Tx",
            Object::string_literal("Control99"),
            Some(b"BT /Helv 12 Tf 4 6 Td (Control99) Tj ET\n"),
            (72.0, 620.0, 300.0, 640.0),
            &[],
        );
        plant_catalog_perms(&src);
        let out = temp_path("n15permsctl-out");
        let report =
            fill_form_with_report(&src, &out, &BTreeMap::new(), true).expect("flatten control");
        assert!(report.unflattenable.is_empty(), "N15 control: {report:?}");
        assert!(
            catalog_has_perms(&out),
            "N15 control: /Perms without any signature must be preserved"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    // ---- 0.4.10 fix A (opus-review-049 §4): N2, N3, N4, N5, N9, N10, N14 ----

    #[test]
    fn n2_0410_self_referencing_form_xobject_flatten_is_bounded() {
        // N2: /AP content `/F Do` x4 with /F pointing at the AP stream
        // itself. Pre-fix this is ~4^17 stream decodes (hangs; the red
        // run is timeout-guarded). Post-fix the cycle is unprovable
        // (= shows, like undecodable) and flatten completes at once.
        //
        // 0.4.11 policy update (N5): a cycle is now `Unknown`, not
        // `Shows`. For a VALUED field an Unknown appearance must not
        // bake-and-drop the value (the 0.4.10 expectation pinned that
        // loss): the field is kept live + reported with its cyclic
        // /AP preserved, and nothing is baked onto the page. The
        // bound itself is now pinned by the step-counter seam in
        // `n5_0411_shows_walk_seam_is_bounded_by_count` instead of a
        // wall-clock limit.
        let mut doc = Document::with_version("1.7");
        let content_id = crate::add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"BT /F1 11 Tf 72 700 Td (PageHead) Tj ET\n".to_vec(),
        );
        let ap_id = crate::add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"/F Do /F Do /F Do /F Do\n".to_vec(),
        );
        if let Ok(Object::Stream(stream)) = doc.get_object_mut(ap_id) {
            let mut xobjects = Dictionary::new();
            xobjects.set("F", Object::Reference(ap_id));
            let mut resources = Dictionary::new();
            resources.set("XObject", Object::Dictionary(xobjects));
            stream.dict.set("Resources", Object::Dictionary(resources));
        }
        let mut ap = Dictionary::new();
        ap.set("N", Object::Reference(ap_id));
        let widget_id = merged_widget(
            &mut doc,
            "Tx",
            "CycleForm",
            Object::string_literal("KeepMe99"),
            (72.0, 620.0, 300.0, 640.0),
            &[
                ("AP", Object::Dictionary(ap)),
                ("DA", Object::string_literal("/Helv 12 Tf 0 g")),
            ],
        );
        let src = finish_doc(
            &mut doc,
            "n2cycle0410",
            vec![widget_id],
            vec![widget_id],
            content_id,
            None,
        );
        let out = temp_path("n2cycle0410-out");
        let report =
            fill_form_with_report(&src, &out, &BTreeMap::new(), true).expect("flatten cyclic AP");
        assert_eq!(
            report.unflattenable,
            vec!["CycleForm".to_string()],
            "N2-0410/N5-0411: cyclic AP on a valued field is Unknown => kept + reported: {report:?}"
        );
        assert!(
            !list_fields(&out).expect("list").is_empty(),
            "N2-0410/N5-0411: cyclic-valued field must stay live (AP unknown, value not dropped)"
        );
        assert!(
            all_stream_text(&out).contains("/F Do"),
            "N2-0410/N5-0411: cyclic appearance must be preserved on the kept widget"
        );
        let page = String::from_utf8_lossy(&page_content_bytes(&out)).into_owned();
        assert!(
            !page.contains("RZPDELFlat"),
            "N2-0410/N5-0411: unknown AP must not bake-and-drop the valued field: {page}"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn n3_0410_self_referencing_filter_array_flatten_is_bounded() {
        // N3: /Filter 12 0 R where 12 is an array of 20 references to
        // itself. Pre-fix resolution expands ~20^depth objects (red run
        // is timeout/ulimit-guarded). Post-fix the entry is left
        // unresolved => undecodable => baked as-is, completing at once.
        use std::io::Write;
        let mut doc = Document::with_version("1.7");
        let content_id = crate::add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"BT /F1 11 Tf 72 700 Td (PageHead) Tj ET\n".to_vec(),
        );
        let plain: &[u8] = b"BT /Helv 12 Tf 4 6 Td (Caption99) Tj ET\n";
        let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
        encoder.write_all(plain).expect("compress AP fixture");
        let coded = encoder.finish().expect("finish AP fixture");
        let filter_id = doc.add_object(Object::Array(vec![]));
        if let Ok(obj) = doc.get_object_mut(filter_id) {
            *obj = Object::Array(vec![Object::Reference(filter_id); 20]);
        }
        let mut ap_dict = Dictionary::new();
        ap_dict.set("Filter", Object::Reference(filter_id));
        let ap_id = doc.add_object(Object::Stream(lopdf::Stream::new(ap_dict, coded)));
        let mut ap = Dictionary::new();
        ap.set("N", Object::Reference(ap_id));
        let widget_id = merged_widget(
            &mut doc,
            "Btn",
            "Pushy",
            Object::Name(b"Off".to_vec()),
            (72.0, 620.0, 300.0, 640.0),
            &[
                ("Ff", Object::Integer(1 << 16)),
                ("AP", Object::Dictionary(ap)),
            ],
        );
        let src = finish_doc(
            &mut doc,
            "n3selffilter0410",
            vec![widget_id],
            vec![widget_id],
            content_id,
            None,
        );
        let out = temp_path("n3selffilter0410-out");
        // Seam instead of a wall-clock limit (0.4.11): the resolver
        // must stop with references left unresolved (the caller's
        // undecodable signal), proving bounded termination by
        // construction — reverted, this call expands ~20^depth.
        {
            let doc = Document::load(&src).expect("reload filter fixture");
            let resolved = resolve_filter_entry(&doc, &Object::Reference(filter_id));
            match resolved {
                Object::Array(items) => {
                    assert!(
                        items.iter().any(|i| matches!(i, Object::Reference(_))),
                        "N3-0410 seam: self-referencing /Filter must be left partly unresolved"
                    );
                }
                other => panic!("N3-0410 seam: unexpected resolved filter shape: {other:?}"),
            }
        }
        let report = fill_form_with_report(&src, &out, &BTreeMap::new(), true)
            .expect("flatten self-referencing filter AP");
        assert!(report.unflattenable.is_empty(), "N3-0410: {report:?}");
        assert!(
            list_fields(&out).expect("list").is_empty(),
            "N3-0410: pushbutton must flatten away"
        );
        let page = String::from_utf8_lossy(&page_content_bytes(&out)).into_owned();
        assert!(
            page.contains("/RZPDELFlat1 Do"),
            "N3-0410: undecodable appearance must be baked, not detached: {page}"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn n4_0410_whitespace_only_value_flattens() {
        // N4 path 1: /V ( ) with a whitespace-only AP flattens away.
        let (src, _id) = single_text_fixture(
            "n4ws0410",
            "WsOnly",
            "Tx",
            Object::string_literal(" "),
            Some(b"BT /Helv 12 Tf 4 6 Td ( ) Tj ET\n"),
            (72.0, 620.0, 300.0, 640.0),
            &[],
        );
        let out = temp_path("n4ws0410-out");
        let report =
            fill_form_with_report(&src, &out, &BTreeMap::new(), true).expect("flatten ws-only /V");
        assert!(
            report.unflattenable.is_empty(),
            "N4-0410 path1: whitespace-only value must not be kept+reported: {report:?}"
        );
        assert!(
            list_fields(&out).expect("list").is_empty(),
            "N4-0410 path1: whitespace-only field must flatten away"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);

        // N4 path 2: fill " " then flatten in one call flattens away.
        let (src, _id) = single_text_fixture(
            "n4wsfill0410",
            "WsFill",
            "Tx",
            Object::string_literal(""),
            None,
            (72.0, 620.0, 300.0, 640.0),
            &[],
        );
        let mut values = BTreeMap::new();
        values.insert("WsFill".to_string(), FieldValue::Text(" ".to_string()));
        let out = temp_path("n4wsfill0410-out");
        let report =
            fill_form_with_report(&src, &out, &values, true).expect("fill+flatten ws-only");
        assert!(
            report.unflattenable.is_empty(),
            "N4-0410 path2: filled whitespace-only value must not be kept+reported: {report:?}"
        );
        assert!(
            list_fields(&out).expect("list").is_empty(),
            "N4-0410 path2: filled whitespace-only field must flatten away"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn n5_0410_need_appearances_array_value_keeps_appearance() {
        // N5: flag set, multi-select /V [(A99) (B99)] with a correct
        // AP: field is kept + reported, and its /AP survives intact.
        let (src, _id) = single_text_fixture(
            "n5array0410",
            "MultiSel",
            "Tx",
            Object::Array(vec![
                Object::string_literal("A99"),
                Object::string_literal("B99"),
            ]),
            Some(b"BT /Helv 12 Tf 4 6 Td (Chosen99) Tj ET\n"),
            (72.0, 620.0, 300.0, 640.0),
            &[],
        );
        set_acroform_entries(&src, &[("NeedAppearances", Object::Boolean(true))]);
        let out = temp_path("n5array0410-out");
        let report =
            fill_form_with_report(&src, &out, &BTreeMap::new(), true).expect("flatten array /V");
        assert_eq!(
            report.unflattenable,
            vec!["MultiSel".to_string()],
            "N5-0410: array-valued field must be kept + reported: {report:?}"
        );
        assert!(
            all_stream_text(&out).contains("Chosen99"),
            "N5-0410: kept widget's /AP content must be preserved, not blanked"
        );
        let page = String::from_utf8_lossy(&page_content_bytes(&out)).into_owned();
        assert!(
            !page.contains("RZPDELFlat"),
            "N5-0410: kept appearance must not be baked onto the page: {page}"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn n9_0410_bad_adler_flate_regenerates_and_undecodable_never_blanked() {
        use std::io::Write;
        // Case 1: valued field, border-only AP, bad Adler-32 (last
        // byte flipped). Inflation yields usable output => decodable
        // => border judged as showing nothing => value regenerated.
        let mut doc = Document::with_version("1.7");
        let content_id = crate::add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"BT /F1 11 Tf 72 700 Td (PageHead) Tj ET\n".to_vec(),
        );
        let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
        encoder
            .write_all(b"q 0 0 200 20 re f Q\n")
            .expect("compress border AP");
        let mut coded = encoder.finish().expect("finish border AP");
        assert!(coded.len() > 4, "N9 fixture: zlib stream too short");
        let last = coded.len() - 1;
        coded[last] ^= 0xFF;
        let mut ap_dict = Dictionary::new();
        ap_dict.set("Filter", Object::Name(b"FlateDecode".to_vec()));
        let ap_id = doc.add_object(Object::Stream(lopdf::Stream::new(ap_dict, coded)));
        let mut ap = Dictionary::new();
        ap.set("N", Object::Reference(ap_id));
        let widget_id = merged_widget(
            &mut doc,
            "Tx",
            "BadAdler",
            Object::string_literal("KeepMe99"),
            (72.0, 620.0, 300.0, 640.0),
            &[
                ("AP", Object::Dictionary(ap)),
                ("DA", Object::string_literal("/Helv 12 Tf 0 g")),
            ],
        );
        let src = finish_doc(
            &mut doc,
            "n9badadler0410",
            vec![widget_id],
            vec![widget_id],
            content_id,
            None,
        );
        let out = temp_path("n9badadler0410-out");
        let report = fill_form_with_report(&src, &out, &BTreeMap::new(), true)
            .expect("flatten bad-Adler AP");
        assert!(report.unflattenable.is_empty(), "N9-0410 case1: {report:?}");
        assert!(
            all_stream_text(&out).contains("(KeepMe99)"),
            "N9-0410 case1: bad-checksum border AP must be judged from inflation and the value regenerated"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);

        // Case 2: flag set, empty /V, wholly undecodable border AP.
        // Never blank an undecodable stream: it bakes as-is.
        let mut doc = Document::with_version("1.7");
        let content_id = crate::add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"BT /F1 11 Tf 72 700 Td (PageHead) Tj ET\n".to_vec(),
        );
        let mut ap_dict = Dictionary::new();
        ap_dict.set("Filter", Object::Name(b"FlateDecode".to_vec()));
        let ap_id = doc.add_object(Object::Stream(lopdf::Stream::new(
            ap_dict,
            b"this is not zlib data at all 0123456789".to_vec(),
        )));
        let mut ap = Dictionary::new();
        ap.set("N", Object::Reference(ap_id));
        let widget_id = merged_widget(
            &mut doc,
            "Tx",
            "UndecBorder",
            Object::string_literal(""),
            (72.0, 620.0, 300.0, 640.0),
            &[
                ("AP", Object::Dictionary(ap)),
                ("DA", Object::string_literal("/Helv 12 Tf 0 g")),
            ],
        );
        let src = finish_doc(
            &mut doc,
            "n9undec0410",
            vec![widget_id],
            vec![widget_id],
            content_id,
            None,
        );
        set_acroform_entries(&src, &[("NeedAppearances", Object::Boolean(true))]);
        let out = temp_path("n9undec0410-out");
        let report = fill_form_with_report(&src, &out, &BTreeMap::new(), true)
            .expect("flatten undecodable border AP");
        assert!(report.unflattenable.is_empty(), "N9-0410 case2: {report:?}");
        let page = String::from_utf8_lossy(&page_content_bytes(&out)).into_owned();
        assert!(
            page.contains("/RZPDELFlat1 Do"),
            "N9-0410 case2: undecodable AP must bake as-is, never be blanked: {page}"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn n10_0410_empty_filter_array_appearance_is_baked() {
        // N10: /Filter [] with uncompressed painting content. lopdf
        // returns zero bytes for an empty filter array; the raw
        // content must be judged instead (pushbutton baked).
        let mut doc = Document::with_version("1.7");
        let content_id = crate::add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"BT /F1 11 Tf 72 700 Td (PageHead) Tj ET\n".to_vec(),
        );
        let mut ap_dict = Dictionary::new();
        ap_dict.set("Filter", Object::Array(vec![]));
        let ap_id = crate::add_stream_object(&mut doc, ap_dict, b"q 0 0 200 20 re f Q\n".to_vec());
        let mut ap = Dictionary::new();
        ap.set("N", Object::Reference(ap_id));
        let widget_id = merged_widget(
            &mut doc,
            "Btn",
            "Pushy",
            Object::Name(b"Off".to_vec()),
            (72.0, 620.0, 300.0, 640.0),
            &[
                ("Ff", Object::Integer(1 << 16)),
                ("AP", Object::Dictionary(ap)),
            ],
        );
        let src = finish_doc(
            &mut doc,
            "n10emptyfilter0410",
            vec![widget_id],
            vec![widget_id],
            content_id,
            None,
        );
        let out = temp_path("n10emptyfilter0410-out");
        let report = fill_form_with_report(&src, &out, &BTreeMap::new(), true)
            .expect("flatten /Filter [] AP");
        assert!(report.unflattenable.is_empty(), "N10-0410: {report:?}");
        assert!(
            list_fields(&out).expect("list").is_empty(),
            "N10-0410: pushbutton must flatten away"
        );
        let page = String::from_utf8_lossy(&page_content_bytes(&out)).into_owned();
        assert!(
            page.contains("/RZPDELFlat1 Do"),
            "N10-0410: /Filter [] appearance must be baked, not detached: {page}"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn n14_0410_nested_form_inheriting_resources_shows_value() {
        // N14: AP -> /Inner99 Do (form with NO own /Resources) ->
        // /Img99 Do resolved through the AP's (parent) resources,
        // where Img99 shows text. The AP therefore shows a value and
        // bakes as-is; it must not be replaced by regenerated /V text.
        let mut doc = Document::with_version("1.7");
        let content_id = crate::add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"BT /F1 11 Tf 72 700 Td (PageHead) Tj ET\n".to_vec(),
        );
        let img_id = crate::add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"BT /Helv 12 Tf 4 6 Td (Inherited99) Tj ET\n".to_vec(),
        );
        let inner_id =
            crate::add_stream_object(&mut doc, Dictionary::new(), b"/Img99 Do\n".to_vec());
        let mut xobjects = Dictionary::new();
        xobjects.set("Inner99", Object::Reference(inner_id));
        xobjects.set("Img99", Object::Reference(img_id));
        let mut resources = Dictionary::new();
        resources.set("XObject", Object::Dictionary(xobjects));
        let mut ap_dict = Dictionary::new();
        ap_dict.set("Resources", Object::Dictionary(resources));
        let ap_id = crate::add_stream_object(&mut doc, ap_dict, b"/Inner99 Do\n".to_vec());
        let mut ap = Dictionary::new();
        ap.set("N", Object::Reference(ap_id));
        let widget_id = merged_widget(
            &mut doc,
            "Tx",
            "InheritRes",
            Object::string_literal("OtherVal99"),
            (72.0, 620.0, 300.0, 640.0),
            &[
                ("AP", Object::Dictionary(ap)),
                ("DA", Object::string_literal("/Helv 12 Tf 0 g")),
            ],
        );
        let src = finish_doc(
            &mut doc,
            "n14inherit0410",
            vec![widget_id],
            vec![widget_id],
            content_id,
            None,
        );
        let out = temp_path("n14inherit0410-out");
        let report = fill_form_with_report(&src, &out, &BTreeMap::new(), true)
            .expect("flatten inherited AP");
        assert!(report.unflattenable.is_empty(), "N14-0410: {report:?}");
        assert!(
            list_fields(&out).expect("list").is_empty(),
            "N14-0410: field must flatten away"
        );
        let all = all_stream_text(&out);
        assert!(
            all.contains("Inherited99"),
            "N14-0410: inherited-resources text must be baked as-is: {all}"
        );
        assert!(
            !all.contains("(OtherVal99)"),
            "N14-0410: /V must not replace a value-showing inherited AP: {all}"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    // ---- 0.4.11 fix A (opus-review-0410 §5): N1, N2, N3, N5, N6, N7, N12 ----

    #[test]
    fn n1_0411_self_referencing_value_array_is_valued_and_bounded() {
        // N1: /V 12 0 R with object 12 = [12 0 R 12 0 R]. Pre-fix
        // object_has_value_depth recurses ~2^128 times (hang). Post-fix
        // the cycle is unprovable => valued => kept + reported.
        let mut doc = Document::with_version("1.7");
        let content_id = crate::add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"BT /F1 11 Tf 72 700 Td (PageHead) Tj ET\n".to_vec(),
        );
        let v_id = doc.add_object(Object::Array(vec![]));
        if let Ok(obj) = doc.get_object_mut(v_id) {
            *obj = Object::Array(vec![Object::Reference(v_id), Object::Reference(v_id)]);
        }
        let widget_id = merged_widget(
            &mut doc,
            "Tx",
            "CycleVal",
            Object::Reference(v_id),
            (72.0, 620.0, 300.0, 640.0),
            &[("DA", Object::string_literal("/Helv 12 Tf 0 g"))],
        );
        let src = finish_doc(
            &mut doc,
            "n1cycleval0411",
            vec![widget_id],
            vec![widget_id],
            content_id,
            None,
        );
        let out = temp_path("n1cycleval0411-out");
        let report =
            fill_form_with_report(&src, &out, &BTreeMap::new(), true).expect("flatten cyclic /V");
        assert_eq!(
            report.unflattenable,
            vec!["CycleVal".to_string()],
            "N1-0411: cyclic /V must count as valued (kept, never silently dropped): {report:?}"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn n2_0411_u3000_fill_and_stored_value_never_bake_question_or_stale() {
        // Shape 1: fill "\u{3000}" + flatten in one call. Pre-fix the
        // fill draws "(?) Tj" through winansi_bytes and the field is
        // "not valued", so the `?` bakes unreported.
        let (src, _id) = single_text_fixture(
            "n2u3000fill0411",
            "U3000Fill",
            "Tx",
            Object::string_literal(""),
            None,
            (72.0, 620.0, 300.0, 640.0),
            &[],
        );
        let mut values = BTreeMap::new();
        values.insert(
            "U3000Fill".to_string(),
            FieldValue::Text("\u{3000}".to_string()),
        );
        let out = temp_path("n2u3000fill0411-out");
        let report = fill_form_with_report(&src, &out, &values, true).expect("fill+flatten U+3000");
        assert!(
            report.unflattenable.is_empty(),
            "N2-0411 shape1: {report:?}"
        );
        assert!(
            list_fields(&out).expect("list").is_empty(),
            "N2-0411 shape1: whitespace-only field must flatten away"
        );
        assert!(
            !all_stream_text(&out).contains("(?)"),
            "N2-0411 shape1: U+3000 must never bake as `?`"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);

        // Shape 2: stored /V U+3000, /NeedAppearances set, stale
        // value-showing /AP. Regeneration must blank the stale text
        // (whitespace-only value == empty for display), not bake it.
        let (src, _id) = single_text_fixture(
            "n2u3000stored0411",
            "U3000Stored",
            "Tx",
            encode_pdf_text("\u{3000}"),
            Some(b"BT /Helv 12 Tf 4 6 Td (Stale99) Tj ET\n"),
            (72.0, 620.0, 300.0, 640.0),
            &[],
        );
        set_acroform_entries(&src, &[("NeedAppearances", Object::Boolean(true))]);
        let out = temp_path("n2u3000stored0411-out");
        let report = fill_form_with_report(&src, &out, &BTreeMap::new(), true)
            .expect("flatten stored U+3000");
        assert!(
            report.unflattenable.is_empty(),
            "N2-0411 shape2: {report:?}"
        );
        assert!(
            !all_stream_text(&out).contains("Stale99"),
            "N2-0411 shape2: stale AP text must be blanked for a whitespace-only /V"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn n3_0411_many_missing_xobject_names_are_charged() {
        // N3: 600 `/Missing99 Do` ops, /XObject holds only other
        // names. Pre-fix each Do clones the dicts and returns false
        // before charge() => judged empty => /V regenerated. Post-fix
        // every Do is charged first; exhaustion is Unknown => the
        // valued field is kept + reported, never silently regenerated.
        let mut doc = Document::with_version("1.7");
        let content_id = crate::add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"BT /F1 11 Tf 72 700 Td (PageHead) Tj ET\n".to_vec(),
        );
        let other_id =
            crate::add_stream_object(&mut doc, Dictionary::new(), b"q 0 0 4 4 re f Q\n".to_vec());
        let mut xobjects = Dictionary::new();
        for i in 0..20 {
            let key = format!("Other{i}");
            xobjects.set(key.as_str(), Object::Reference(other_id));
        }
        let mut resources = Dictionary::new();
        resources.set("XObject", Object::Dictionary(xobjects));
        let mut ap_dict = Dictionary::new();
        ap_dict.set("Resources", Object::Dictionary(resources));
        let ap_content = "/Missing99 Do\n".repeat(600).into_bytes();
        let ap_id = crate::add_stream_object(&mut doc, ap_dict, ap_content);
        let mut ap = Dictionary::new();
        ap.set("N", Object::Reference(ap_id));
        let widget_id = merged_widget(
            &mut doc,
            "Tx",
            "MissingNames",
            Object::string_literal("KeepMe99"),
            (72.0, 620.0, 300.0, 640.0),
            &[
                ("AP", Object::Dictionary(ap)),
                ("DA", Object::string_literal("/Helv 12 Tf 0 g")),
            ],
        );
        let src = finish_doc(
            &mut doc,
            "n3missing0411",
            vec![widget_id],
            vec![widget_id],
            content_id,
            None,
        );
        let out = temp_path("n3missing0411-out");
        let report =
            fill_form_with_report(&src, &out, &BTreeMap::new(), true).expect("flatten missing Do");
        assert_eq!(
            report.unflattenable,
            vec!["MissingNames".to_string()],
            "N3-0411: missing-name exhaustion is unknown => kept + reported: {report:?}"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn n5_0411_unknown_appearances_are_never_blanked() {
        // Flag set, /V () in every shape: only a provably SHOWING
        // appearance may be blanked. Unknown (parse failure,
        // undecodable nested form, cycle, exhausted budget) bakes
        // as-is. Pre-fix every shape below reports "shows" and is
        // blanked, so no RZPDELFlat placement reaches the page.
        // Shape A: undecodable nested form.
        {
            let mut doc = Document::with_version("1.7");
            let content_id = crate::add_stream_object(
                &mut doc,
                Dictionary::new(),
                b"BT /F1 11 Tf 72 700 Td (PageHead) Tj ET\n".to_vec(),
            );
            let mut bad_dict = Dictionary::new();
            bad_dict.set("Filter", Object::Name(b"FlateDecode".to_vec()));
            let bad_id = doc.add_object(Object::Stream(lopdf::Stream::new(
                bad_dict,
                b"this is not zlib data at all 0123456789".to_vec(),
            )));
            let mut xobjects = Dictionary::new();
            xobjects.set("Bad99", Object::Reference(bad_id));
            let mut resources = Dictionary::new();
            resources.set("XObject", Object::Dictionary(xobjects));
            let mut ap_dict = Dictionary::new();
            ap_dict.set("Resources", Object::Dictionary(resources));
            let ap_id = crate::add_stream_object(&mut doc, ap_dict, b"/Bad99 Do\n".to_vec());
            let mut ap = Dictionary::new();
            ap.set("N", Object::Reference(ap_id));
            let widget_id = merged_widget(
                &mut doc,
                "Tx",
                "NestedUndec",
                Object::string_literal(""),
                (72.0, 620.0, 300.0, 640.0),
                &[
                    ("AP", Object::Dictionary(ap)),
                    ("DA", Object::string_literal("/Helv 12 Tf 0 g")),
                ],
            );
            let src = finish_doc(
                &mut doc,
                "n5nested0411",
                vec![widget_id],
                vec![widget_id],
                content_id,
                None,
            );
            set_acroform_entries(&src, &[("NeedAppearances", Object::Boolean(true))]);
            let out = temp_path("n5nested0411-out");
            let report =
                fill_form_with_report(&src, &out, &BTreeMap::new(), true).expect("flatten nested");
            assert!(report.unflattenable.is_empty(), "N5-0411 A: {report:?}");
            let page = String::from_utf8_lossy(&page_content_bytes(&out)).into_owned();
            assert!(
                page.contains("/RZPDELFlat1 Do"),
                "N5-0411 A: undecodable nested form must bake as-is, never blanked: {page}"
            );
            let _ = std::fs::remove_file(&src);
            let _ = std::fs::remove_file(&out);
        }
        // Shape B: cyclic form.
        {
            let mut doc = Document::with_version("1.7");
            let content_id = crate::add_stream_object(
                &mut doc,
                Dictionary::new(),
                b"BT /F1 11 Tf 72 700 Td (PageHead) Tj ET\n".to_vec(),
            );
            let ap_id =
                crate::add_stream_object(&mut doc, Dictionary::new(), b"/F Do /F Do\n".to_vec());
            if let Ok(Object::Stream(stream)) = doc.get_object_mut(ap_id) {
                let mut xobjects = Dictionary::new();
                xobjects.set("F", Object::Reference(ap_id));
                let mut resources = Dictionary::new();
                resources.set("XObject", Object::Dictionary(xobjects));
                stream.dict.set("Resources", Object::Dictionary(resources));
            }
            let mut ap = Dictionary::new();
            ap.set("N", Object::Reference(ap_id));
            let widget_id = merged_widget(
                &mut doc,
                "Tx",
                "CycleEmpty",
                Object::string_literal(""),
                (72.0, 620.0, 300.0, 640.0),
                &[
                    ("AP", Object::Dictionary(ap)),
                    ("DA", Object::string_literal("/Helv 12 Tf 0 g")),
                ],
            );
            let src = finish_doc(
                &mut doc,
                "n5cycle0411",
                vec![widget_id],
                vec![widget_id],
                content_id,
                None,
            );
            set_acroform_entries(&src, &[("NeedAppearances", Object::Boolean(true))]);
            let out = temp_path("n5cycle0411-out");
            let report =
                fill_form_with_report(&src, &out, &BTreeMap::new(), true).expect("flatten cycle");
            assert!(report.unflattenable.is_empty(), "N5-0411 B: {report:?}");
            let page = String::from_utf8_lossy(&page_content_bytes(&out)).into_owned();
            assert!(
                page.contains("/RZPDELFlat1 Do"),
                "N5-0411 B: cyclic AP must bake as-is, never blanked: {page}"
            );
            let _ = std::fs::remove_file(&src);
            let _ = std::fs::remove_file(&out);
        }
        // Shape C: budget exhaustion over 300 distinct border tiles.
        {
            let mut doc = Document::with_version("1.7");
            let content_id = crate::add_stream_object(
                &mut doc,
                Dictionary::new(),
                b"BT /F1 11 Tf 72 700 Td (PageHead) Tj ET\n".to_vec(),
            );
            let mut xobjects = Dictionary::new();
            let mut ap_content = Vec::new();
            for i in 0..300 {
                let mut tile_dict = Dictionary::new();
                tile_dict.set("Resources", Object::Dictionary(Dictionary::new()));
                let tile_id =
                    crate::add_stream_object(&mut doc, tile_dict, b"q 0 0 4 4 re f Q\n".to_vec());
                let key = format!("T{i}");
                xobjects.set(key.as_str(), Object::Reference(tile_id));
                ap_content.extend_from_slice(format!("/T{i} Do\n").as_bytes());
            }
            let mut resources = Dictionary::new();
            resources.set("XObject", Object::Dictionary(xobjects));
            let mut ap_dict = Dictionary::new();
            ap_dict.set("Resources", Object::Dictionary(resources));
            let ap_id = crate::add_stream_object(&mut doc, ap_dict, ap_content);
            let mut ap = Dictionary::new();
            ap.set("N", Object::Reference(ap_id));
            let widget_id = merged_widget(
                &mut doc,
                "Tx",
                "ExhaustEmpty",
                Object::string_literal(""),
                (72.0, 620.0, 300.0, 640.0),
                &[
                    ("AP", Object::Dictionary(ap)),
                    ("DA", Object::string_literal("/Helv 12 Tf 0 g")),
                ],
            );
            let src = finish_doc(
                &mut doc,
                "n5exhaust0411",
                vec![widget_id],
                vec![widget_id],
                content_id,
                None,
            );
            set_acroform_entries(&src, &[("NeedAppearances", Object::Boolean(true))]);
            let out = temp_path("n5exhaust0411-out");
            let report = fill_form_with_report(&src, &out, &BTreeMap::new(), true)
                .expect("flatten exhausted");
            assert!(report.unflattenable.is_empty(), "N5-0411 C: {report:?}");
            let page = String::from_utf8_lossy(&page_content_bytes(&out)).into_owned();
            assert!(
                page.contains("/RZPDELFlat1 Do"),
                "N5-0411 C: exhausted-budget AP must bake as-is, never blanked: {page}"
            );
            let _ = std::fs::remove_file(&src);
            let _ = std::fs::remove_file(&out);
        }
        // Shape D: content that fails to parse (crafted inline
        // image that panics lopdf's parser — the guarded decode
        // returns Err, which pre-fix folded into "shows").
        {
            let (src, _id) = single_text_fixture(
                "n5parse0411",
                "ParseFail",
                "Tx",
                Object::string_literal(""),
                Some(b"BI /W 1 /H 1 /BPC 8 ID x EI"),
                (72.0, 620.0, 300.0, 640.0),
                &[],
            );
            set_acroform_entries(&src, &[("NeedAppearances", Object::Boolean(true))]);
            let out = temp_path("n5parse0411-out");
            let report =
                fill_form_with_report(&src, &out, &BTreeMap::new(), true).expect("flatten parse");
            assert!(report.unflattenable.is_empty(), "N5-0411 D: {report:?}");
            let page = String::from_utf8_lossy(&page_content_bytes(&out)).into_owned();
            assert!(
                page.contains("/RZPDELFlat1 Do"),
                "N5-0411 D: panicking-parse AP must bake as-is, never blanked: {page}"
            );
            let _ = std::fs::remove_file(&src);
            let _ = std::fs::remove_file(&out);
        }
    }

    #[test]
    fn n6_0411_repeated_tile_over_256_do_regenerates_value() {
        // N6: /AP draws one border-only tile 300 times. Pre-fix the
        // per-Do charge exhausts the budget before the memo lookup,
        // exhaustion counts as showing, tiles bake and /V is lost.
        // Post-fix the memo hit is free: the AP is provably empty and
        // the value is regenerated.
        let mut doc = Document::with_version("1.7");
        let content_id = crate::add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"BT /F1 11 Tf 72 700 Td (PageHead) Tj ET\n".to_vec(),
        );
        let mut tile_dict = Dictionary::new();
        tile_dict.set("Resources", Object::Dictionary(Dictionary::new()));
        let tile_id = crate::add_stream_object(&mut doc, tile_dict, b"q 0 0 4 4 re f Q\n".to_vec());
        let mut xobjects = Dictionary::new();
        xobjects.set("Tile99", Object::Reference(tile_id));
        let mut resources = Dictionary::new();
        resources.set("XObject", Object::Dictionary(xobjects));
        let mut ap_dict = Dictionary::new();
        ap_dict.set("Resources", Object::Dictionary(resources));
        let ap_content = "/Tile99 Do\n".repeat(300).into_bytes();
        let ap_id = crate::add_stream_object(&mut doc, ap_dict, ap_content);
        let mut ap = Dictionary::new();
        ap.set("N", Object::Reference(ap_id));
        let widget_id = merged_widget(
            &mut doc,
            "Tx",
            "TileValue",
            Object::string_literal("KeepMe99"),
            (72.0, 620.0, 300.0, 640.0),
            &[
                ("AP", Object::Dictionary(ap)),
                ("DA", Object::string_literal("/Helv 12 Tf 0 g")),
            ],
        );
        let src = finish_doc(
            &mut doc,
            "n6tile0411",
            vec![widget_id],
            vec![widget_id],
            content_id,
            None,
        );
        let out = temp_path("n6tile0411-out");
        let report =
            fill_form_with_report(&src, &out, &BTreeMap::new(), true).expect("flatten tile AP");
        assert!(report.unflattenable.is_empty(), "N6-0411: {report:?}");
        assert!(
            all_stream_text(&out).contains("(KeepMe99)"),
            "N6-0411: value must be regenerated over a provably empty 300-Do tile AP"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn n7_0411_whitespace_value_generation_agrees() {
        // Shape A: /V ( ) with a border-only /AP. The border must be
        // kept/baked (an empty /V keeps it), not replaced by a
        // generated "( ) Tj".
        let (src, _id) = single_text_fixture(
            "n7border0411",
            "WsBorder",
            "Tx",
            Object::string_literal(" "),
            Some(b"q 0 0 200 20 re f Q\n"),
            (72.0, 620.0, 300.0, 640.0),
            &[],
        );
        let out = temp_path("n7border0411-out");
        let report =
            fill_form_with_report(&src, &out, &BTreeMap::new(), true).expect("flatten ws border");
        assert!(report.unflattenable.is_empty(), "N7-0411 A: {report:?}");
        assert!(
            all_stream_text(&out).contains("re f"),
            "N7-0411 A: border-only AP must survive a whitespace-only /V"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);

        // Shape B: flag set, multiline /V (\n) with a stale
        // value-showing /AP. No display text => no multiline
        // exemption: the stale text is blanked, not baked.
        let (src, _id) = single_text_fixture(
            "n7multinl0411",
            "WsMultiline",
            "Tx",
            Object::string_literal("\n"),
            Some(b"BT /Helv 12 Tf 4 6 Td (Stale99) Tj ET\n"),
            (72.0, 620.0, 300.0, 640.0),
            &[("Ff", Object::Integer(FF_MULTILINE))],
        );
        set_acroform_entries(&src, &[("NeedAppearances", Object::Boolean(true))]);
        let out = temp_path("n7multinl0411-out");
        let report = fill_form_with_report(&src, &out, &BTreeMap::new(), true)
            .expect("flatten ws multiline");
        assert!(report.unflattenable.is_empty(), "N7-0411 B: {report:?}");
        assert!(
            !all_stream_text(&out).contains("Stale99"),
            "N7-0411 B: whitespace-only multiline /V must not exempt stale AP text"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn n12_0411_top_level_ap_inherits_page_resources() {
        // N12: the /AP stream has no /Resources and draws a
        // page-level XObject. Renderers inherit the page resources,
        // so the AP shows its value and must bake as-is (not be
        // replaced by regenerated /V text).
        let mut doc = Document::with_version("1.7");
        let content_id = crate::add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"BT /F1 11 Tf 72 700 Td (PageHead) Tj ET\n".to_vec(),
        );
        let ap_id = crate::add_stream_object(&mut doc, Dictionary::new(), b"/Img99 Do\n".to_vec());
        let mut ap = Dictionary::new();
        ap.set("N", Object::Reference(ap_id));
        let widget_id = merged_widget(
            &mut doc,
            "Tx",
            "PageRes",
            Object::string_literal("OtherVal99"),
            (72.0, 620.0, 300.0, 640.0),
            &[
                ("AP", Object::Dictionary(ap)),
                ("DA", Object::string_literal("/Helv 12 Tf 0 g")),
            ],
        );
        let src = finish_doc(
            &mut doc,
            "n12page0411",
            vec![widget_id],
            vec![widget_id],
            content_id,
            None,
        );
        // Give the page /Resources with the Img99 XObject.
        {
            let mut doc = Document::load(&src).expect("reload for page resources");
            let (_, page_id) = doc.get_pages().into_iter().next().expect("one page");
            let mut xobjects = Dictionary::new();
            xobjects.set("Img99", Object::Null);
            let mut resources = Dictionary::new();
            resources.set("XObject", Object::Dictionary(xobjects));
            if let Ok(page) = doc.get_dictionary_mut(page_id) {
                page.set("Resources", Object::Dictionary(resources));
            }
            let fresh_img = crate::add_stream_object(
                &mut doc,
                Dictionary::new(),
                b"BT /Helv 12 Tf 4 6 Td (Page99) Tj ET\n".to_vec(),
            );
            if let Ok(page) = doc.get_dictionary_mut(page_id) {
                if let Ok(Object::Dictionary(res)) = page.get_mut(b"Resources") {
                    if let Ok(Object::Dictionary(xo)) = res.get_mut(b"XObject") {
                        xo.set("Img99", Object::Reference(fresh_img));
                    }
                }
            }
            doc.save(&src).expect("save page resources");
        }
        let out = temp_path("n12page0411-out");
        let report =
            fill_form_with_report(&src, &out, &BTreeMap::new(), true).expect("flatten page-res AP");
        assert!(report.unflattenable.is_empty(), "N12-0411: {report:?}");
        let all = all_stream_text(&out);
        assert!(
            !all.contains("(OtherVal99)"),
            "N12-0411: inherited page-level image counts as showing; /V must not replace it: {all}"
        );
        assert!(
            all.contains("Page99"),
            "N12-0411: page-level form must survive: {all}"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn n1_0411_has_value_walk_steps_are_bounded_by_count() {
        // Seam (N1): the /V walk must terminate by COUNT, not by
        // wall-clock. Reverted to the depth-only recursion this
        // fixture is ~2^128 visits and never returns.
        let mut doc = Document::with_version("1.7");
        let v_id = doc.add_object(Object::Array(vec![]));
        if let Ok(obj) = doc.get_object_mut(v_id) {
            *obj = Object::Array(vec![Object::Reference(v_id), Object::Reference(v_id)]);
        }
        let mut walk = HasValueWalk::new();
        let valued = walk.visit(&doc, &Object::Reference(v_id), 0);
        assert!(
            valued,
            "N1-0411 seam: cyclic /V counts as valued (unprovable)"
        );
        assert!(
            walk.steps_used <= MAX_HAS_VALUE_STEPS,
            "N1-0411 seam: steps_used {} exceeds budget {}",
            walk.steps_used,
            MAX_HAS_VALUE_STEPS
        );
        assert!(
            walk.steps_used <= 4,
            "N1-0411 seam: self-reference must short-circuit in a few steps, used {}",
            walk.steps_used
        );
    }

    #[test]
    fn n5_0411_shows_walk_seam_is_bounded_by_count() {
        // Seam (N3/N5/N6): drive the shows-value walk directly and
        // assert on its counters — no wall-clock. (a) 600 missing
        // names charge against the step budget and end Unknown;
        // (b) a memoised tile drawn twice costs ONE step total and
        // its decoded bytes are charged once.
        let mut doc = Document::with_version("1.7");
        let mut tile_dict = Dictionary::new();
        tile_dict.set("Resources", Object::Dictionary(Dictionary::new()));
        let tile_id = crate::add_stream_object(&mut doc, tile_dict, b"q 0 0 4 4 re f Q\n".to_vec());
        let mut xobjects = Dictionary::new();
        xobjects.set("Tile99", Object::Reference(tile_id));
        let mut resources = Dictionary::new();
        resources.set("XObject", Object::Dictionary(xobjects));
        let mut ap_dict = Dictionary::new();
        ap_dict.set("Resources", Object::Dictionary(resources));

        // (a) missing names are charged, exhaustion is Unknown.
        let missing = "/Missing99 Do\n".repeat(600).into_bytes();
        let mut walk = ShowsValueWalk::new();
        let state =
            stream_has_value_painting_operator_depth(&doc, &ap_dict, None, &missing, 0, &mut walk);
        assert_eq!(
            state,
            ShowsValue::Unknown,
            "N5-0411 seam(a): exhausted missing names"
        );
        assert_eq!(
            walk.steps_used, MAX_SHOWS_VALUE_STEPS,
            "N5-0411 seam(a): every step charged, none free"
        );

        // (b) memo hit is free; bytes charged once.
        let mut walk = ShowsValueWalk::new();
        let one = b"/Tile99 Do\n".to_vec();
        let first =
            stream_has_value_painting_operator_depth(&doc, &ap_dict, None, &one, 0, &mut walk);
        assert_eq!(
            first,
            ShowsValue::Empty,
            "N5-0411 seam(b): border tile shows nothing"
        );
        assert_eq!(
            walk.steps_used, 1,
            "N5-0411 seam(b): first draw charges one step"
        );
        let bytes_after_first = walk.bytes_left;
        assert!(
            bytes_after_first < MAX_SHOWS_VALUE_BYTES,
            "N5-0411 seam(b): decoded tile bytes must be charged"
        );
        let second =
            stream_has_value_painting_operator_depth(&doc, &ap_dict, None, &one, 0, &mut walk);
        assert_eq!(
            second,
            ShowsValue::Empty,
            "N5-0411 seam(b): memoised result replayed"
        );
        assert_eq!(
            walk.steps_used, 1,
            "N5-0411 seam(b): memo hit must be free (300-Do tile case)"
        );
        assert_eq!(
            walk.bytes_left, bytes_after_first,
            "N5-0411 seam(b): memo hit must not re-charge bytes"
        );
    }

    #[test]
    fn n5_0412_repeated_undecodable_form_inflates_once() {
        // N5 (0.4.12): an undecodable nested form drawn 256 times
        // must be inflated ONCE per walk (memoised Unknown), not
        // once per Do. Seam: `form_decodes` counts actual
        // `stream_bytes_resolved` calls — no wall-clock. Pre-fix
        // every Do re-inflates: form_decodes == 256.
        let mut doc = Document::with_version("1.7");
        let mut big_dict = Dictionary::new();
        big_dict.set("Resources", Object::Dictionary(Dictionary::new()));
        big_dict.set("Filter", Object::Name(b"FlateDecode".to_vec()));
        let big_id = doc.add_object(Object::Stream(lopdf::Stream::new(
            big_dict,
            b"this is not a zlib stream at all, not even close".to_vec(),
        )));
        let mut xobjects = Dictionary::new();
        xobjects.set("Big99", Object::Reference(big_id));
        let mut resources = Dictionary::new();
        resources.set("XObject", Object::Dictionary(xobjects));
        let mut ap_dict = Dictionary::new();
        ap_dict.set("Resources", Object::Dictionary(resources));

        let ap_bytes = "/Big99 Do\n".repeat(256).into_bytes();
        let mut walk = ShowsValueWalk::new();
        let state =
            stream_has_value_painting_operator_depth(&doc, &ap_dict, None, &ap_bytes, 0, &mut walk);
        assert_eq!(
            state,
            ShowsValue::Unknown,
            "N5-0412: undecodable form is Unknown"
        );
        assert_eq!(
            walk.form_decodes, 1,
            "N5-0412: undecodable form must inflate once per walk, inflated {}",
            walk.form_decodes
        );
        assert_eq!(
            walk.steps_used, 1,
            "N5-0412: memoised Unknown draws must be free, steps_used {}",
            walk.steps_used
        );
    }

    #[test]
    fn n5_0412_oversized_form_repeated_inflates_once() {
        // N5 (0.4.12): a form decoding to >32 MiB (over the walk's
        // whole byte budget) drawn repeatedly must also inflate
        // once per walk. The coded stream is ~33 KB of Flate;
        // validation inflates up to 32 MiB+1 per attempt pre-fix.
        let mut doc = Document::with_version("1.7");
        let mut big_dict = Dictionary::new();
        big_dict.set("Resources", Object::Dictionary(Dictionary::new()));
        let big_id = crate::add_stream_object(&mut doc, big_dict, vec![b' '; 33 * 1024 * 1024]);
        let mut xobjects = Dictionary::new();
        xobjects.set("Big99", Object::Reference(big_id));
        let mut resources = Dictionary::new();
        resources.set("XObject", Object::Dictionary(xobjects));
        let mut ap_dict = Dictionary::new();
        ap_dict.set("Resources", Object::Dictionary(resources));

        let ap_bytes = "/Big99 Do\n".repeat(4).into_bytes();
        let mut walk = ShowsValueWalk::new();
        let state =
            stream_has_value_painting_operator_depth(&doc, &ap_dict, None, &ap_bytes, 0, &mut walk);
        assert_eq!(
            state,
            ShowsValue::Unknown,
            "N5-0412: oversized form is Unknown"
        );
        assert_eq!(
            walk.form_decodes, 1,
            "N5-0412: oversized form must inflate once per walk, inflated {}",
            walk.form_decodes
        );
    }

    #[test]
    fn n5_0412_byte_budget_exhaustion_stops_inflation() {
        // N5 (0.4.12): a failed byte charge must SPEND the budget
        // (bytes_left := 0) and stop further inflation in the walk.
        // Pre-fix the charge deducts nothing, so the second form
        // inflates too (form_decodes == 2) and bytes_left stays 8.
        let mut doc = Document::with_version("1.7");
        let mut xobjects = Dictionary::new();
        for name in ["F199", "F298"] {
            let mut form_dict = Dictionary::new();
            form_dict.set("Resources", Object::Dictionary(Dictionary::new()));
            let form_id =
                crate::add_stream_object(&mut doc, form_dict, b"q 0 0 4 4 re f Q\n".to_vec());
            xobjects.set(name, Object::Reference(form_id));
        }
        let mut resources = Dictionary::new();
        resources.set("XObject", Object::Dictionary(xobjects));
        let mut ap_dict = Dictionary::new();
        ap_dict.set("Resources", Object::Dictionary(resources));

        let mut walk = ShowsValueWalk::new();
        walk.bytes_left = 8; // less than one decoded form (17 bytes)
        let ap_bytes = b"/F199 Do /F298 Do\n".to_vec();
        let state =
            stream_has_value_painting_operator_depth(&doc, &ap_dict, None, &ap_bytes, 0, &mut walk);
        assert_eq!(
            state,
            ShowsValue::Unknown,
            "N5-0412: byte exhaustion is Unknown"
        );
        assert_eq!(
            walk.bytes_left, 0,
            "N5-0412: failed charge must set bytes_left to 0, left {}",
            walk.bytes_left
        );
        assert_eq!(
            walk.form_decodes, 1,
            "N5-0412: walk must stop inflating once the byte budget is spent, decoded {}",
            walk.form_decodes
        );
    }

    #[test]
    fn n10_0412_pages_inherited_resources_count_as_showing() {
        // N10 (0.4.12): same shape as n12_0411, but the /Resources
        // live ONLY on the /Pages node (inherited page attribute),
        // not on the page. Renderers resolve the AP's page-level
        // image through inheritance, so it shows its value and
        // must bake as-is instead of being replaced by /V text.
        let mut doc = Document::with_version("1.7");
        let content_id = crate::add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"BT /F1 11 Tf 72 700 Td (PageHead) Tj ET\n".to_vec(),
        );
        let ap_id = crate::add_stream_object(&mut doc, Dictionary::new(), b"/Img99 Do\n".to_vec());
        let mut ap = Dictionary::new();
        ap.set("N", Object::Reference(ap_id));
        let widget_id = merged_widget(
            &mut doc,
            "Tx",
            "PagesRes",
            Object::string_literal("OtherVal99"),
            (72.0, 620.0, 300.0, 640.0),
            &[
                ("AP", Object::Dictionary(ap)),
                ("DA", Object::string_literal("/Helv 12 Tf 0 g")),
            ],
        );
        let src = finish_doc(
            &mut doc,
            "n10pages0412",
            vec![widget_id],
            vec![widget_id],
            content_id,
            None,
        );
        // Put the Img99 XObject on the /Pages node only; the page
        // itself gets NO /Resources entry.
        {
            let mut doc = Document::load(&src).expect("reload for pages resources");
            let (_, page_id) = doc.get_pages().into_iter().next().expect("one page");
            let pages_id = doc
                .get_dictionary(page_id)
                .expect("page dict")
                .get(b"Parent")
                .expect("page parent")
                .as_reference()
                .expect("parent ref");
            let fresh_img = crate::add_stream_object(
                &mut doc,
                Dictionary::new(),
                b"BT /Helv 12 Tf 4 6 Td (Page99) Tj ET\n".to_vec(),
            );
            let mut xobjects = Dictionary::new();
            xobjects.set("Img99", Object::Reference(fresh_img));
            let mut resources = Dictionary::new();
            resources.set("XObject", Object::Dictionary(xobjects));
            if let Ok(pages) = doc.get_dictionary_mut(pages_id) {
                pages.set("Resources", Object::Dictionary(resources));
            }
            doc.save(&src).expect("save pages resources");
        }
        let out = temp_path("n10pages0412-out");
        let report = fill_form_with_report(&src, &out, &BTreeMap::new(), true)
            .expect("flatten pages-res AP");
        assert!(report.unflattenable.is_empty(), "N10-0412: {report:?}");
        let all = all_stream_text(&out);
        assert!(
            !all.contains("(OtherVal99)"),
            "N10-0412: /Pages-inherited image counts as showing; /V must not replace it: {all}"
        );
        assert!(
            all.contains("Page99"),
            "N10-0412: inherited page-level form must survive: {all}"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn n3_0413_direct_inherited_rejected_form_inflates_once() {
        // N3 (0.4.13, base N5 residual): a form with NO /Resources
        // drawn from an appearance with a DIRECT /Resources has no
        // (form, resources) cache key, so the 0.4.12 memo never
        // applies; and its decode rejection returned before
        // `charge_bytes`, so the byte budget never moved. A garbage-
        // Flate form exercises the same Err-before-charge branch as
        // an oversized form, at ~50 coded bytes instead of 33 MiB,
        // so the red run stays small. Seam: `form_decodes` must be
        // 1 (decode failures memoised by form id alone) and the
        // rejection must have charged the byte cap. Pre-fix:
        // form_decodes == 256, steps_used == 256, bytes untouched.
        let mut doc = Document::with_version("1.7");
        let mut big_dict = Dictionary::new();
        // Deliberately NO /Resources on the form itself.
        big_dict.set("Filter", Object::Name(b"FlateDecode".to_vec()));
        let big_id = doc.add_object(Object::Stream(lopdf::Stream::new(
            big_dict,
            b"this is not a zlib stream at all, not even close".to_vec(),
        )));
        let mut xobjects = Dictionary::new();
        xobjects.set("Big99", Object::Reference(big_id));
        let mut resources = Dictionary::new();
        resources.set("XObject", Object::Dictionary(xobjects));
        let mut ap_dict = Dictionary::new();
        // DIRECT /Resources on the appearance: no stable id, so the
        // pre-fix cache_key is None for this form.
        ap_dict.set("Resources", Object::Dictionary(resources));

        let ap_bytes = "/Big99 Do\n".repeat(256).into_bytes();
        let mut walk = ShowsValueWalk::new();
        let state =
            stream_has_value_painting_operator_depth(&doc, &ap_dict, None, &ap_bytes, 0, &mut walk);
        assert_eq!(
            state,
            ShowsValue::Unknown,
            "N3-0413: rejected form is Unknown"
        );
        assert_eq!(
            walk.form_decodes, 1,
            "N3-0413: direct-inherited rejected form must inflate once per walk, inflated {}",
            walk.form_decodes
        );
        assert_eq!(
            walk.steps_used, 1,
            "N3-0413: memoised decode-failure draws must be free, steps_used {}",
            walk.steps_used
        );
        assert_eq!(
            walk.bytes_left, 0,
            "N3-0413: rejection must charge the byte cap, bytes_left {}",
            walk.bytes_left
        );
    }

    #[test]
    fn n3_0413_distinct_rejected_forms_spend_byte_budget() {
        // N3 (0.4.13), second shape: 256 DISTINCT rejected forms,
        // each with its own /Resources (so memoisation by form id
        // cannot help). Pre-fix every rejection returned before
        // `charge_bytes`, so each form inflated and the byte
        // budget never moved (form_decodes == 256, bytes_left ==
        // MAX). Charging the cap on the rejection path spends the
        // budget on the first form; the spent-budget check then
        // stops all further inflation (form_decodes == 1).
        let mut doc = Document::with_version("1.7");
        let mut xobjects = Dictionary::new();
        let mut ap_bytes = Vec::new();
        for i in 0..256 {
            let mut form_dict = Dictionary::new();
            form_dict.set("Resources", Object::Dictionary(Dictionary::new()));
            form_dict.set("Filter", Object::Name(b"FlateDecode".to_vec()));
            let form_id = doc.add_object(Object::Stream(lopdf::Stream::new(
                form_dict,
                b"this is not a zlib stream at all, not even close".to_vec(),
            )));
            let name = format!("F{i}99");
            xobjects.set(name.as_str(), Object::Reference(form_id));
            ap_bytes.extend_from_slice(format!("/{name} Do\n").as_bytes());
        }
        let mut resources = Dictionary::new();
        resources.set("XObject", Object::Dictionary(xobjects));
        let mut ap_dict = Dictionary::new();
        ap_dict.set("Resources", Object::Dictionary(resources));

        let mut walk = ShowsValueWalk::new();
        let state =
            stream_has_value_painting_operator_depth(&doc, &ap_dict, None, &ap_bytes, 0, &mut walk);
        assert_eq!(
            state,
            ShowsValue::Unknown,
            "N3-0413: rejected forms are Unknown"
        );
        assert_eq!(
            walk.form_decodes, 1,
            "N3-0413: byte budget must be spent after the first rejection, decoded {} forms",
            walk.form_decodes
        );
        assert_eq!(
            walk.bytes_left, 0,
            "N3-0413: rejection must charge the byte cap, bytes_left {}",
            walk.bytes_left
        );
    }

    #[test]
    fn n8_0413_depth_capped_unknown_is_not_memoised() {
        // N8 (0.4.13): a chain of 16 nested forms ends at B, which
        // draws C showing text; the appearance also draws B
        // directly AFTER the chain. Deep in the chain B's expansion
        // hits the depth cap (C is drawn at depth 17) and pre-fix
        // that Unknown was memoised under B's key, so the direct
        // draw replayed it instead of expanding C shallowly.
        // Post-fix depth-cap results are not memoised, so the
        // direct draw resolves to Shows.
        let mut doc = Document::with_version("1.7");
        let mut c_dict = Dictionary::new();
        c_dict.set("Resources", Object::Dictionary(Dictionary::new()));
        let c_id = crate::add_stream_object(&mut doc, c_dict, b"BT (Deep99) Tj ET\n".to_vec());
        let b_id = crate::add_stream_object(&mut doc, Dictionary::new(), b"/Next Do\n".to_vec());
        let mut chain_ids = Vec::new();
        for _ in 0..16 {
            chain_ids.push(crate::add_stream_object(
                &mut doc,
                Dictionary::new(),
                b"/Next Do\n".to_vec(),
            ));
        }
        let set_next = |doc: &mut Document, form_id: ObjectId, target_id: ObjectId| {
            let mut xobjects = Dictionary::new();
            xobjects.set("Next", Object::Reference(target_id));
            let mut resources = Dictionary::new();
            resources.set("XObject", Object::Dictionary(xobjects));
            if let Ok(Object::Stream(stream)) = doc.get_object_mut(form_id) {
                stream.dict.set("Resources", Object::Dictionary(resources));
            }
        };
        set_next(&mut doc, b_id, c_id);
        for window in chain_ids.windows(2) {
            set_next(&mut doc, window[0], window[1]);
        }
        set_next(&mut doc, *chain_ids.last().expect("16 chain forms"), b_id);
        let mut xobjects = Dictionary::new();
        xobjects.set("F199", Object::Reference(chain_ids[0]));
        xobjects.set("B99", Object::Reference(b_id));
        let mut resources = Dictionary::new();
        resources.set("XObject", Object::Dictionary(xobjects));
        let mut ap_dict = Dictionary::new();
        ap_dict.set("Resources", Object::Dictionary(resources));

        let ap_bytes = b"/F199 Do /B99 Do\n".to_vec();
        let mut walk = ShowsValueWalk::new();
        let state =
            stream_has_value_painting_operator_depth(&doc, &ap_dict, None, &ap_bytes, 0, &mut walk);
        assert_eq!(
            state,
            ShowsValue::Shows,
            "N8-0413: direct draw of B must expand C shallowly and prove Shows"
        );
    }

    #[test]
    fn n8_0413_memo_hit_survives_spent_step_budget() {
        // N8 (0.4.13), second half: the memo must be checked BEFORE
        // the spent-budget test. Pre-fix the walk loop skipped
        // every `Do` once a budget was spent, so even a memoised
        // Shows result replayed as Unknown after the last step.
        let mut doc = Document::with_version("1.7");
        let mut tile_dict = Dictionary::new();
        tile_dict.set("Resources", Object::Dictionary(Dictionary::new()));
        let tile_id =
            crate::add_stream_object(&mut doc, tile_dict, b"BT (Tile99) Tj ET\n".to_vec());
        let mut xobjects = Dictionary::new();
        xobjects.set("Tile99", Object::Reference(tile_id));
        let mut resources = Dictionary::new();
        resources.set("XObject", Object::Dictionary(xobjects));
        let mut ap_dict = Dictionary::new();
        ap_dict.set("Resources", Object::Dictionary(resources));

        let one = b"/Tile99 Do\n".to_vec();
        let mut walk = ShowsValueWalk::new();
        let first =
            stream_has_value_painting_operator_depth(&doc, &ap_dict, None, &one, 0, &mut walk);
        assert_eq!(first, ShowsValue::Shows, "N8-0413: tile shows its text");
        assert_eq!(walk.form_decodes, 1, "N8-0413: tile inflated once");
        walk.steps_left = 0; // spend the step budget, as a long walk would
        let second =
            stream_has_value_painting_operator_depth(&doc, &ap_dict, None, &one, 0, &mut walk);
        assert_eq!(
            second,
            ShowsValue::Shows,
            "N8-0413: memoised Shows must replay even with the step budget spent"
        );
        assert_eq!(
            walk.form_decodes, 1,
            "N8-0413: memo hit must not re-inflate"
        );
        assert_eq!(walk.steps_used, 1, "N8-0413: memo hit must be free");
    }

    #[test]
    fn n10_0413_parent_cycle_terminates_unprovable() {
        // N10 (0.4.12) test audit: page_resources_object's /Parent
        // cycle guard was untested (n10_0412 covers one level). A
        // page <-> pages /Parent cycle with no /Resources anywhere
        // must terminate (seen-set) and report unprovable (None),
        // not loop to the depth cap and spin.
        let mut doc = Document::with_version("1.7");
        let page_id = doc.add_object(Object::Dictionary(Dictionary::new()));
        let pages_id = doc.add_object(Object::Dictionary(Dictionary::new()));
        doc.get_dictionary_mut(page_id)
            .expect("page dict")
            .set("Parent", Object::Reference(pages_id));
        doc.get_dictionary_mut(pages_id)
            .expect("pages dict")
            .set("Parent", Object::Reference(page_id));
        assert_eq!(
            page_resources_object(&doc, page_id),
            None,
            "N10-0413: /Parent cycle with no /Resources is unprovable, and must terminate"
        );
    }

    #[test]
    fn n1_0413_has_value_walk_step_budget_exhaustion_is_valued() {
        // N1 test audit (0.4.13): n1_0411's self-referencing array
        // short-circuits at step 2 via the active set, so REMOVING
        // the step budget would still pass it. A wide array of 300
        // nulls charges one step per element at sibling depth (the
        // depth cap never fires): with the budget the walk stops
        // at exactly MAX_HAS_VALUE_STEPS and counts as valued
        // (unprovable); without it the walk returns false after
        // 301 steps. Both asserts fail on budget removal.
        let doc = Document::with_version("1.7");
        let obj = Object::Array((0..300).map(|_| Object::Null).collect());
        let mut walk = HasValueWalk::new();
        let valued = walk.visit(&doc, &obj, 0);
        assert!(
            valued,
            "N1-0413 seam: step-budget exhaustion counts as valued (unprovable)"
        );
        assert_eq!(
            walk.steps_used, MAX_HAS_VALUE_STEPS,
            "N1-0413 seam: walk must stop at the step budget, used {}",
            walk.steps_used
        );
    }

    #[test]
    fn n12_0412_flatten_page_lookups_are_linear() {
        // N12 (0.4.12): flattening N pages x M widgets must not
        // re-scan the page tree per widget repeatedly. Seam:
        // `widget_page_calls` counts widget->page lookups on this
        // thread; with 12 pages x 1 widget the pre-fix code makes
        // several lookups per widget (collect + 2-3 shows-value
        // walks + drawable), i.e. > M. Post-fix the flatten loop
        // passes its page id down: <= M lookups total.
        const PAGES: usize = 12;
        let mut doc = Document::with_version("1.7");
        let content_id = crate::add_stream_object(
            &mut doc,
            Dictionary::new(),
            b"BT /F1 11 Tf 72 700 Td (PageHead) Tj ET\n".to_vec(),
        );
        let mut pages = Dictionary::new();
        pages.set("Type", Object::Name(b"Pages".to_vec()));
        pages.set("Count", Object::Integer(PAGES as i64));
        let pages_id = doc.add_object(Object::Dictionary(pages));
        let mut kids: Vec<Object> = Vec::new();
        let mut fields: Vec<ObjectId> = Vec::new();
        for i in 0..PAGES {
            let ap_id = crate::add_stream_object(
                &mut doc,
                Dictionary::new(),
                format!("BT /Helv 12 Tf 4 6 Td (Val{i}) Tj ET\n").into_bytes(),
            );
            let mut ap = Dictionary::new();
            ap.set("N", Object::Reference(ap_id));
            let widget_id = merged_widget(
                &mut doc,
                "Tx",
                &format!("Field{i}"),
                Object::string_literal(format!("Val{i}").as_str()),
                (72.0, 620.0, 300.0, 640.0),
                &[
                    ("AP", Object::Dictionary(ap)),
                    ("DA", Object::string_literal("/Helv 12 Tf 0 g")),
                ],
            );
            fields.push(widget_id);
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
            page.set("Annots", Object::Array(vec![Object::Reference(widget_id)]));
            let page_id = doc.add_object(Object::Dictionary(page));
            kids.push(Object::Reference(page_id));
        }
        if let Ok(Object::Dictionary(pages_dict)) = doc.get_object_mut(pages_id) {
            pages_dict.set("Kids", Object::Array(kids));
        }
        let mut acro = Dictionary::new();
        acro.set(
            "Fields",
            Object::Array(
                fields
                    .iter()
                    .map(|id| Object::Reference(*id))
                    .collect::<Vec<_>>(),
            ),
        );
        let mut catalog = Dictionary::new();
        catalog.set("Type", Object::Name(b"Catalog".to_vec()));
        catalog.set("Pages", Object::Reference(pages_id));
        catalog.set("AcroForm", Object::Dictionary(acro));
        let catalog_id = doc.add_object(Object::Dictionary(catalog));
        doc.trailer.set("Root", Object::Reference(catalog_id));
        let src = temp_path("n12linear0412");
        doc.save(&src).expect("write multi-page fixture");

        reset_widget_page_calls();
        let out = temp_path("n12linear0412-out");
        let report =
            fill_form_with_report(&src, &out, &BTreeMap::new(), true).expect("flatten multi-page");
        let lookups = widget_page_calls();
        assert!(report.unflattenable.is_empty(), "N12-0412: {report:?}");
        assert!(
            lookups <= PAGES,
            "N12-0412: page lookups must be O(widgets): {lookups} lookups for {PAGES} widgets \
             (pre-fix re-scans 2-4x per widget on top of the collect pass)"
        );
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }
}
