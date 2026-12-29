//! AcroForm inspection and filling.
//!
//! [`list_fields`] walks the catalog `/AcroForm /Fields` tree (including
//! nested kids and merged field/widget dictionaries). [`fill_form`] sets
//! `/V`, generates appearance streams for text/checkbox/radio/dropdown
//! widgets, and optionally flattens widgets into page content.
//!
//! # Limits
//!
//! - Rich-text (`/RV`) fields and widgets carrying custom appearance
//!   streams are out of scope: filling regenerates a simple appearance
//!   (base-14 Helvetica unless an existing `/DA` names a usable font),
//!   so custom widget artwork is replaced.
//! - Flatten fidelity is verified for simple widgets only: the generated
//!   appearance operators are inlined into page content (when resource
//!   names do not collide); otherwise the appearance stream is referenced
//!   as a Form XObject. Multi-line text fields are drawn on one line.
//! - Signature fields cannot be filled (no signing key material here);
//!   attempting to fill one is an [`EditError::UnsupportedField`].

use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use lopdf::{Dictionary, Document, Object, ObjectId};
use serde::{Serialize, Serializer};

use crate::{
    add_page_content, add_page_resource, add_stream_object, decode_pdf_text, encode_pdf_text,
    escape_pdf_literal, fmt_num, get_page_resource, load, page_resources, rect_from_object,
    resolve_dict, save, winansi_bytes, EditError, MAX_OBJECT_DEPTH,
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
    /// Field kind (`text`/`checkbox`/`radio`/`dropdown`/other).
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
        Object::String(bytes, _) => Some(decode_pdf_text(bytes)),
        Object::Name(name) => Some(String::from_utf8_lossy(name).into_owned()),
        Object::Integer(value) => Some(value.to_string()),
        Object::Boolean(value) => Some(value.to_string()),
        _ => None,
    }
}

fn dict_get_text(doc: &Document, dict: &Dictionary, key: &[u8]) -> Option<String> {
    dict.get(key).ok().and_then(|obj| object_text(doc, obj))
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

/// Classify a field from its `/FT` name and `/Ff` flags.
fn classify(ft: Option<&[u8]>, flags: i64) -> FieldType {
    match ft {
        Some(b"Tx") => FieldType::Text,
        Some(b"Ch") => FieldType::Dropdown,
        Some(b"Btn") => {
            if flags & (1 << 15) != 0 {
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
    if let Ok(Object::Array(kids)) = field_dict.get(b"Kids") {
        for kid in kids {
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
/// the qualified name and their `/FT`/`/V`/`/DA` as inherited values.
#[allow(clippy::too_many_arguments)]
fn walk_fields(
    doc: &Document,
    node_id: ObjectId,
    prefix: &str,
    inherited_ft: Option<Vec<u8>>,
    inherited_value: Option<String>,
    inherited_da: Option<String>,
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
    let flags = dict_get_i64(doc, dict, b"Ff").unwrap_or(0);

    let widgets = widget_ids_of(doc, node_id, dict);
    let mut subfields = Vec::new();
    if let Ok(Object::Array(kids)) = dict.get(b"Kids") {
        for kid in kids {
            if let Ok(kid_id) = kid.as_reference() {
                if widgets.contains(&kid_id) {
                    continue;
                }
                subfields.push(kid_id);
            }
        }
    }
    if subfields.is_empty() {
        if !name.is_empty() || ft.is_some() {
            out.push(FieldInfo {
                name,
                field_type: classify(ft.as_deref(), flags),
                field_id: node_id,
                widgets,
                da,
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
        walk_fields(doc, id, "", None, None, None, 0, &mut visited, &mut out);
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
/// (`text`/`checkbox`/`radio`/`dropdown`/other), current value, 1-based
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

/// Page id containing `widget_id` (by scanning `/Annots`).
fn widget_page(doc: &Document, widget_id: ObjectId) -> Option<ObjectId> {
    for (_, page_id) in doc.get_pages() {
        let page_no = doc
            .get_pages()
            .iter()
            .find(|(_, id)| **id == page_id)
            .map(|(no, _)| *no);
        let _ = page_no;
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
            return Some(page_id);
        }
    }
    None
}

/// Apply one field value: set `/V` (+ widget `/AS`) and regenerate the
/// appearance stream(s) for every widget of the field.
fn apply_value(doc: &mut Document, info: &FieldInfo, value: &FieldValue) -> Result<(), EditError> {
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
                let page_id = widget_page(doc, *widget_id);
                let ap_id =
                    text_appearance(doc, page_id, *widget_id, da.as_deref(), rect, &display);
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
            // Accepted values: every widget's on-state, plus /Off.
            let mut accepted: Vec<String> = Vec::new();
            for name in per_widget_on.iter().chain(std::iter::once(&first_on)) {
                if !accepted.contains(name) {
                    accepted.push(name.clone());
                }
            }
            if !accepted.iter().any(|n| n == "Off") {
                accepted.push("Off".to_string());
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
                FieldValue::Bool(true) => first_on.clone(),
                FieldValue::Bool(false) => "Off".to_string(),
                FieldValue::Text(text) => {
                    let trimmed = text.trim();
                    if trimmed.eq_ignore_ascii_case("true")
                        || trimmed.eq_ignore_ascii_case("yes")
                        || trimmed.eq_ignore_ascii_case("on")
                        || trimmed == "1"
                    {
                        first_on.clone()
                    } else if trimmed.eq_ignore_ascii_case("false")
                        || trimmed.eq_ignore_ascii_case("off")
                        || trimmed == "0"
                        || trimmed.is_empty()
                    {
                        "Off".to_string()
                    } else if per_widget_on.iter().any(|on| on == trimmed) {
                        trimmed.to_string()
                    } else {
                        return Err(invalid_export(trimmed));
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
                }
            }
            Ok(())
        }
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

/// Bake one widget's appearance into its page content and detach the
/// widget annotation. Inline baking is used when the appearance's
/// resources can be merged into the page without a name collision with
/// a different object; otherwise the appearance stream is referenced
/// as a Form XObject (its own resources travel with it).
fn flatten_widget(doc: &mut Document, widget_id: ObjectId, page_id: ObjectId, counter: &mut u32) {
    // Detach from /Annots first (bake may re-read the dict).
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

    let Some(ap_id) = widget_appearance_stream(doc, widget_id) else {
        return;
    };
    let rect = widget_rect(doc, widget_id);
    let (ap_content, ap_resources) = match doc.get_object(ap_id) {
        Ok(Object::Stream(stream)) => (
            stream
                .decompressed_content()
                .unwrap_or_else(|_| stream.content.clone()),
            resolve_dict(doc, &Object::Dictionary(stream.dict.clone())).unwrap_or_default(),
        ),
        _ => return,
    };
    if ap_content.is_empty() {
        return;
    }

    // Collect the appearance's resource categories for merging.
    let categories = [
        "Font",
        "XObject",
        "ExtGState",
        "ColorSpace",
        "Pattern",
        "Shading",
    ];
    let mut collision = false;
    for category in categories {
        if let Ok(sub_obj) = ap_resources.get(category.as_bytes()) {
            let Some(sub) = resolve_dict(doc, sub_obj) else {
                continue;
            };
            for (name, value) in sub.iter() {
                if let Some(existing) = get_page_resource(doc, page_id, category, name) {
                    if existing != *value {
                        collision = true;
                    }
                }
            }
        }
    }

    *counter += 1;
    if collision {
        // Form XObject fallback: the stream keeps its own resources.
        let name = format!("RZPDELFlat{}", *counter);
        add_page_resource(
            doc,
            page_id,
            "XObject",
            name.as_bytes(),
            Object::Reference(ap_id),
        );
        let content = format!(
            "q 1 0 0 1 {} {} cm /{} Do Q\n",
            fmt_num(rect[0]),
            fmt_num(rect[1]),
            name
        );
        add_page_content(doc, page_id, content.into_bytes(), false);
        return;
    }

    // Merge appearance resources into the page, then inline the ops.
    for category in categories {
        if let Ok(sub_obj) = ap_resources.get(category.as_bytes()).cloned() {
            if let Some(sub) = resolve_dict(doc, &sub_obj) {
                for (name, value) in sub.iter() {
                    add_page_resource(doc, page_id, category, name, value.clone());
                }
            }
        }
    }
    let mut content =
        format!("q 1 0 0 1 {} {} cm\n", fmt_num(rect[0]), fmt_num(rect[1]),).into_bytes();
    content.extend_from_slice(&ap_content);
    if !ap_content.ends_with(b"\n") {
        content.push(b'\n');
    }
    content.extend_from_slice(b"Q\n");
    add_page_content(doc, page_id, content, false);
    let _ = page_resources(doc, page_id);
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
/// the result is a field-less, text-searchable page.
///
/// # Limits
///
/// See the module docs: rich-text and custom-appearance widgets are out
/// of scope; flatten fidelity is verified for simple widgets.
pub fn fill_form(
    input: &Path,
    out: &Path,
    values: &BTreeMap<String, FieldValue>,
    flatten: bool,
) -> Result<(), EditError> {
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

    let by_name: BTreeMap<&str, &FieldInfo> = fields
        .iter()
        .map(|info| (info.name.as_str(), info))
        .collect();
    for (name, value) in values {
        if let Some(info) = by_name.get(name.as_str()) {
            apply_value(&mut doc, info, value)?;
        }
    }

    if flatten {
        // Bake every widget (filled or not) that has an appearance,
        // then drop the whole AcroForm: remaining widget objects
        // become unreachable and are pruned below.
        let mut counter = 0u32;
        let mut widgets: Vec<(ObjectId, ObjectId)> = Vec::new();
        for info in &fields {
            for widget_id in &info.widgets {
                if let Some(page_id) = widget_page(&doc, *widget_id) {
                    widgets.push((*widget_id, page_id));
                }
            }
        }
        for (widget_id, page_id) in widgets {
            flatten_widget(&mut doc, widget_id, page_id, &mut counter);
        }
        if let Ok(catalog_id) = doc.trailer.get(b"Root").and_then(Object::as_reference) {
            if let Ok(catalog) = doc.get_dictionary_mut(catalog_id) {
                let _ = catalog.remove(b"AcroForm");
            }
        }
        doc.prune_objects();
    }

    save(&mut doc, out)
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
}
