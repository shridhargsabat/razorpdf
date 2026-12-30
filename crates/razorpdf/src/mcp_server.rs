//! MCP JSON-RPC 2.0 server over stdio (newline-delimited messages).
//!
//! Speaks the MCP stdio transport: one JSON-RPC object per line on stdin,
//! one response line per request on stdout. Methods: `initialize`, `ping`,
//! `tools/list`, `tools/call` with tools `parse_pdf`, `inspect_pdf_layout`,
//! `extract_pdf_tables`, `get_pdf_toc`, `search_pdf_chunks`,
//! `read_pdf_page_range`, `render_pdf_region`, `extract_pdf_schema`,
//! `diff_pdfs`, `extract_pdf_annotations_and_forms`, and the editing tools
//! `merge_pdfs`, `split_pdf`, `rotate_pdf_pages`, `encrypt_pdf`,
//! `decrypt_pdf`, `stamp_pdf`, `add_pdf_watermark`,
//! `list_pdf_form_fields`, `fill_pdf_form`, `replace_pdf_text`, and
//! `redraw_pdf_page`. Tool failures return
//! `isError` results per MCP convention; malformed traffic gets JSON-RPC
//! protocol errors.

use std::future::Future;
use std::num::NonZeroUsize;
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::time::SystemTime;

use anyhow::Result;
use lru::LruCache;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::Mutex;

use razorpdf_core::{
    assembler, emitter, extractor, geometry, search, triage,
    vlm::{HttpVlmProvider, MockVlmProvider, NoVlmProvider, TesseractProvider},
    BBox, GroundedChunk, OcrMode, ParsedDocument, ParserConfig,
};

const PROTOCOL_VERSION: &str = "2024-11-05";
const SERVER_NAME: &str = "razorpdf";
const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Start serving MCP tools over stdin/stdout; returns on EOF.
pub async fn run() -> Result<()> {
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let mut stdout = tokio::io::stdout();
    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        if let Some(response) = handle_message(&line).await {
            let mut out = serde_json::to_string(&response)?;
            out.push('\n');
            stdout.write_all(out.as_bytes()).await?;
            stdout.flush().await?;
        }
    }
    Ok(())
}

/// Handle one raw line; `None` for notifications (no response).
async fn handle_message(line: &str) -> Option<Value> {
    let msg: Value = match serde_json::from_str(line) {
        Ok(value) => value,
        Err(_) => return Some(error_response(Value::Null, -32700, "Parse error")),
    };
    // JSON-RPC notification (no id): acknowledge silently.
    msg.get("id")?;
    let id = msg.get("id").cloned().unwrap_or(Value::Null);
    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
    if msg.get("jsonrpc") != Some(&json!("2.0")) || method.is_empty() {
        return Some(error_response(id, -32600, "Invalid Request"));
    }
    match method {
        "initialize" => Some(success_response(
            id,
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {"tools": {}},
                "serverInfo": {"name": SERVER_NAME, "version": SERVER_VERSION},
            }),
        )),
        "ping" => Some(success_response(id, json!({}))),
        "tools/list" => Some(success_response(id, tools_list())),
        "tools/call" => Some(tools_call(id, msg.get("params")).await),
        _ => Some(error_response(id, -32601, "Method not found")),
    }
}

fn success_response(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn error_response(id: Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

/// MCP `content` wrapper for tool results.
fn text_content(text: String, is_error: bool) -> Value {
    if is_error {
        json!({"content": [{"type": "text", "text": text}], "isError": true})
    } else {
        json!({"content": [{"type": "text", "text": text}]})
    }
}

fn tools_list() -> Value {
    let mut list = json!({
        "tools": [
            {
                "name": "parse_pdf",
                "description": "Parse a PDF into Markdown plus grounded RAG chunks with page bounding boxes.",
                "inputSchema": {
                    "type": "object",
                    "required": ["path"],
                    "properties": {
                        "path": {"type": "string", "description": "Absolute path to the input PDF."},
                        "vlm_url": {"type": "string", "description": "OpenAI-compatible vision endpoint for messy regions (optional)."},
                        "mock_vlm": {"type": "boolean", "description": "Resolve VLM regions with the deterministic offline mock (default false)."},
                        "ocr": {"type": "string", "enum": ["none", "tesseract"], "description": "Offline OCR provider for scanned regions: 'tesseract' runs the local tesseract CLI (no network, no API key) and takes precedence over vlm_url; 'none' disables OCR including RAZORPDF_OCR. Omit to use RAZORPDF_OCR (default none)."}
                    }
                }
            },
            {
                "name": "inspect_pdf_layout",
                "description": "Report per-page layout stats, complexity scores, and triage regions without full parsing.",
                "inputSchema": {
                    "type": "object",
                    "required": ["path"],
                    "properties": {
                        "path": {"type": "string", "description": "Absolute path to the input PDF."}
                    }
                }
            },
            {
                "name": "extract_pdf_tables",
                "description": "Extract tables as structured rows: deterministic vector grids plus VLM-resolved (or raw-text) borderless regions.",
                "inputSchema": {
                    "type": "object",
                    "required": ["path"],
                    "properties": {
                        "path": {"type": "string", "description": "Absolute path to the input PDF."},
                        "mock_vlm": {"type": "boolean", "description": "Resolve borderless regions with the offline mock (default false)."}
                    }
                }
            },
            {
                "name": "get_pdf_toc",
                "description": "Document outline: page count, nested heading tree with page numbers and chunk ids, plus per-page complexity scores.",
                "inputSchema": {
                    "type": "object",
                    "required": ["path"],
                    "properties": {
                        "path": {"type": "string", "description": "Absolute path to the input PDF."}
                    }
                }
            },
            {
                "name": "search_pdf_chunks",
                "description": "BM25 + phrase-match retrieval over grounded chunks; returns chunk text with page numbers and bounding boxes.",
                "inputSchema": {
                    "type": "object",
                    "required": ["path", "query"],
                    "properties": {
                        "path": {"type": "string", "description": "Absolute path to the input PDF."},
                        "query": {"type": "string", "description": "Search query (terms + exact-phrase boost)."},
                        "top_k": {"type": "integer", "description": "Max hits to return (default 5)."}
                    }
                }
            },
            {
                "name": "read_pdf_page_range",
                "description": "Read Markdown plus grounded chunks for pages start_page..=end_page (1-based, inclusive).",
                "inputSchema": {
                    "type": "object",
                    "required": ["path"],
                    "properties": {
                        "path": {"type": "string", "description": "Absolute path to the input PDF."},
                        "start_page": {"type": "integer", "description": "First page, 1-based (default 1)."},
                        "end_page": {"type": "integer", "description": "Last page, 1-based inclusive (default: last page)."}
                    }
                }
            },
            {
                "name": "render_pdf_region",
                "description": "Crop a page region to WebP (padded, optionally highlighted) and return it as an MCP image block.",
                "inputSchema": {
                    "type": "object",
                    "required": ["path", "page", "bbox"],
                    "properties": {
                        "path": {"type": "string", "description": "Absolute path to the input PDF."},
                        "page": {"type": "integer", "description": "Page number, 1-based."},
                        "bbox": {"type": "array", "description": "Region [x0, y0, x1, y1] in PDF points (top-left origin)."},
                        "highlight": {"type": "boolean", "description": "Draw the citation highlight + border (default true)."}
                    }
                }
            },
            {
                "name": "extract_pdf_schema",
                "description": "Extract structured JSON matching a JSON Schema via AcroForm, inline/spatial key-value, and table-column matching, with per-field bbox provenance.",
                "inputSchema": {
                    "type": "object",
                    "required": ["path", "schema"],
                    "properties": {
                        "path": {"type": "string", "description": "Absolute path to the input PDF."},
                        "schema": {"type": "object", "description": "JSON Schema object with properties (and optional required)."}
                    }
                }
            },
            {
                "name": "diff_pdfs",
                "description": "Compare two PDF revisions block-by-block (Unchanged/Modified/Added/Removed) with bounding boxes and a Markdown redline.",
                "inputSchema": {
                    "type": "object",
                    "required": ["old_path", "new_path"],
                    "properties": {
                        "old_path": {"type": "string", "description": "Absolute path to the old revision PDF."},
                        "new_path": {"type": "string", "description": "Absolute path to the new revision PDF."}
                    }
                }
            },
            {
                "name": "extract_pdf_annotations_and_forms",
                "description": "List hyperlink annotations (/URI), AcroForm field values, and linked footnotes with page numbers and bounding boxes.",
                "inputSchema": {
                    "type": "object",
                    "required": ["path"],
                    "properties": {
                        "path": {"type": "string", "description": "Absolute path to the input PDF."}
                    }
                }
            },
            {
                "name": "merge_pdfs",
                "description": "Merge PDFs in order into one output PDF; optionally add one outline bookmark per input. Pages are concatenated in the given order.",
                "inputSchema": {
                    "type": "object",
                    "required": ["paths", "output"],
                    "properties": {
                        "paths": {"type": "array", "items": {"type": "string"}, "description": "Absolute paths to input PDFs, in merge order."},
                        "output": {"type": "string", "description": "Absolute path of the merged output PDF (created or overwritten)."},
                        "bookmarks": {"type": "boolean", "description": "Add one outline bookmark per input file (default false)."}
                    }
                }
            },
            {
                "name": "split_pdf",
                "description": "Extract 1-based page ranges (e.g. \"1-3,7,9-\") from a PDF into an output PDF; optionally rotate kept pages.",
                "inputSchema": {
                    "type": "object",
                    "required": ["path", "ranges", "output"],
                    "properties": {
                        "path": {"type": "string", "description": "Absolute path to the input PDF."},
                        "ranges": {"type": "string", "description": "1-based page ranges to keep, e.g. \"1-3,7,9-\"."},
                        "output": {"type": "string", "description": "Absolute path of the output PDF (created or overwritten)."},
                        "rotate": {"type": "integer", "description": "Also rotate kept pages by 90, 180 or 270 degrees (optional)."}
                    }
                }
            },
            {
                "name": "rotate_pdf_pages",
                "description": "Rotate pages by 90, 180 or 270 degrees (added to any existing /Rotate). Pages are 1-based; omit `pages` to rotate all.",
                "inputSchema": {
                    "type": "object",
                    "required": ["path", "output", "degrees"],
                    "properties": {
                        "path": {"type": "string", "description": "Absolute path to the input PDF."},
                        "output": {"type": "string", "description": "Absolute path of the output PDF (created or overwritten)."},
                        "degrees": {"type": "integer", "description": "Rotation to add: 90, 180 or 270."},
                        "pages": {"anyOf": [{"type": "integer"}, {"type": "string"}], "description": "Page number (integer) or 1-based page ranges to rotate, e.g. 2 or \"1-3,7\" (optional; default all pages)."},
                        "page": {"anyOf": [{"type": "integer"}, {"type": "string"}], "description": "Alias for `pages`: page number (integer) or 1-based page ranges to rotate, e.g. 2 or \"1-3,7\" (optional; default all pages)."}
                    }
                }
            },
            {
                "name": "encrypt_pdf",
                "description": "AES-256 encrypt a PDF into an output file with user and owner passwords. Passwords are never echoed in results or errors.",
                "inputSchema": {
                    "type": "object",
                    "required": ["path", "output", "user_password"],
                    "properties": {
                        "path": {"type": "string", "description": "Absolute path to the input PDF."},
                        "output": {"type": "string", "description": "Absolute path of the encrypted output PDF (created or overwritten)."},
                        "user_password": {"type": "string", "description": "User password for the encrypted PDF."},
                        "owner_password": {"type": "string", "description": "Owner password (optional; defaults to the user password)."}
                    }
                }
            },
            {
                "name": "decrypt_pdf",
                "description": "Decrypt an AES-256 (or legacy) encrypted PDF into an output file. A wrong password is a tool error; the password is never echoed.",
                "inputSchema": {
                    "type": "object",
                    "required": ["path", "output", "password"],
                    "properties": {
                        "path": {"type": "string", "description": "Absolute path to the encrypted PDF."},
                        "output": {"type": "string", "description": "Absolute path of the decrypted output PDF (created or overwritten)."},
                        "password": {"type": "string", "description": "User or owner password."}
                    }
                }
            },
            {
                "name": "stamp_pdf",
                "description": "Stamp text or an image (PNG/JPEG) onto PDF pages at PDF user-space coordinates (origin bottom-left). Exactly one of `text` or `image` is required.",
                "inputSchema": {
                    "type": "object",
                    "required": ["path", "output"],
                    "properties": {
                        "path": {"type": "string", "description": "Absolute path to the input PDF."},
                        "output": {"type": "string", "description": "Absolute path of the stamped output PDF (created or overwritten)."},
                        "text": {"type": "string", "description": "Text to stamp (alternative to `image`)."},
                        "image": {"type": "string", "description": "Absolute path to a PNG/JPEG image to stamp (alternative to `text`)."},
                        "page": {"anyOf": [{"type": "integer"}, {"type": "string"}], "description": "Page number (integer) or 1-based page ranges to stamp, e.g. 2 or \"1-3,7\" (optional; default all pages)."},
                        "x": {"type": "number", "description": "X coordinate in PDF points (default 72)."},
                        "y": {"type": "number", "description": "Y coordinate in PDF points (default 72)."},
                        "font_size": {"type": "number", "description": "Font size in points for text stamps (default 24)."},
                        "rotation": {"type": "number", "description": "Rotation in degrees counter-clockwise for text stamps (default 0)."},
                        "opacity": {"type": "number", "description": "Opacity 0..=1 (default 1)."},
                        "color": {"description": "Stamp colour for text: [r,g,b] floats in 0..=1 (default [0,0,0])."},
                        "font": {"type": "string", "description": "Base-14 font name for text stamps (default Helvetica)."},
                        "width": {"type": "number", "description": "Placed image width in points (default 200)."},
                        "height": {"type": "number", "description": "Placed image height in points (default 100)."}
                    }
                }
            },
            {
                "name": "add_pdf_watermark",
                "description": "Overlay (or underlay with `under: true`) the first page of a stamp PDF onto every page, scaling it to each page's /MediaBox.",
                "inputSchema": {
                    "type": "object",
                    "required": ["path", "output", "stamp_pdf"],
                    "properties": {
                        "path": {"type": "string", "description": "Absolute path to the input PDF."},
                        "output": {"type": "string", "description": "Absolute path of the watermarked output PDF (created or overwritten)."},
                        "stamp_pdf": {"type": "string", "description": "Absolute path to the one-page stamp PDF."},
                        "under": {"type": "boolean", "description": "Place the stamp under existing page content (default false)."}
                    }
                }
            },
            {
                "name": "list_pdf_form_fields",
                "description": "List AcroForm fields: name, type (text/checkbox/radio/dropdown), current value, 1-based page, and widget bbox.",
                "inputSchema": {
                    "type": "object",
                    "required": ["path"],
                    "properties": {
                        "path": {"type": "string", "description": "Absolute path to the input PDF."}
                    }
                }
            },
            {
                "name": "fill_pdf_form",
                "description": "Fill AcroForm fields by name (string/boolean values) and optionally flatten widgets into page content. Unknown field names are a tool error listing them.",
                "inputSchema": {
                    "type": "object",
                    "required": ["path", "output", "values"],
                    "properties": {
                        "path": {"type": "string", "description": "Absolute path to the input PDF."},
                        "output": {"type": "string", "description": "Absolute path of the filled output PDF (created or overwritten)."},
                        "values": {"type": "object", "description": "Map of field name to string or boolean value."},
                        "flatten": {"type": "boolean", "description": "Bake appearances into page content and remove all widgets (default false)."}
                    }
                }
            },
            {
                "name": "replace_pdf_text",
                "description": "Redact-and-retype text occurrences: blank the matching text-showing operators, paint an opaque rectangle over each occurrence bbox, and draw the replacement as real Helvetica text at the original baseline. Bbox-based, not a layout rewrite; multi-span, rotated, and overflowing matches are reported (skipped/overflowed), never silently edited.",
                "inputSchema": {
                    "type": "object",
                    "required": ["path", "output", "rules"],
                    "properties": {
                        "path": {"type": "string", "description": "Absolute path to the input PDF."},
                        "output": {"type": "string", "description": "Absolute path of the output PDF (created or overwritten)."},
                        "rules": {"type": "array", "description": "Rules: \\\"find=>replace\\\" strings or {find, replace} objects.", "items": {"type": "string"}},
                        "page": {"anyOf": [{"type": "integer"}, {"type": "string"}], "description": "Page number (integer) or 1-based page ranges to search, e.g. 2 or \"1-3,7\" (optional; default all pages)."},
                        "pages": {"anyOf": [{"type": "integer"}, {"type": "string"}], "description": "Alias for `page`."},
                        "font_size": {"type": "number", "description": "Explicit replacement font size in points (optional; default fits the bbox)."},
                        "fill": {"description": "Redaction rectangle fill: [r,g,b] floats in 0..=1 or \\\"#RRGGBB\\\" string (default white)."},
                        "text_color": {"description": "Replacement text colour: [r,g,b] or \\\"#RRGGBB\\\" (default black)."}
                    }
                }
            },
            {
                "name": "redraw_pdf_page",
                "description": "EXPERIMENTAL: render one page, send it plus an instruction to a caller-supplied image-capable OpenAI-compatible chat-completions endpoint (this tool dials the network), and replace the page with the returned image, optionally adding an invisible tesseract OCR text layer. Requires image_response=true; text-only endpoints fail with a clear error.",
                "inputSchema": {
                    "type": "object",
                    "required": ["path", "output", "page", "instruction"],
                    "properties": {
                        "path": {"type": "string", "description": "Absolute path to the input PDF."},
                        "output": {"type": "string", "description": "Absolute path of the output PDF (created or overwritten)."},
                        "page": {"type": "integer", "description": "1-based page number to redraw."},
                        "instruction": {"type": "string", "description": "Instruction describing the redraw."},
                        "vlm_url": {"type": "string", "description": "Image-capable chat-completions endpoint URL (optional if RAZORPDF_VLM_URL is set)."},
                        "vlm_model": {"type": "string", "description": "Model id (optional)."},
                        "image_response": {"type": "boolean", "description": "Declare the endpoint returns images (required true; default false)."},
                        "ocr": {"type": "boolean", "description": "Re-hydrate an invisible OCR text layer with tesseract when present (default true)."},
                        "dpi": {"type": "integer", "description": "Render DPI for the page image (default 150)."}
                    }
                }
            }
        ]
    });
    // MCP tool annotations (ToolAnnotations): every tool declares all four
    // hints explicitly so hosts and directories never infer them. Parsing
    // tools are read-only, non-destructive, and side-effect idempotent; only
    // `parse_pdf` and `redraw_pdf_page` can touch the network
    // (caller-supplied `vlm_url` or the `RAZORPDF_VLM_URL` env var), so they
    // alone are open-world. (`parse_pdf` with `ocr: "tesseract"` never dials
    // out, but the tool-level hint stays true because the vlm_url path
    // remains.) The editing tools write files: not read-only,
    // destructive (they create/overwrite the output). `rotate_pdf_pages`
    // is idempotent (same input and arguments write the same bytes to the
    // output path); `encrypt_pdf` (fresh keys per call) and
    // `redraw_pdf_page` (model-generated output) are not.
    if let Some(tools) = list.get_mut("tools").and_then(Value::as_array_mut) {
        for tool in tools {
            let name = tool.get("name").and_then(Value::as_str).unwrap_or("");
            let editing = matches!(
                name,
                "merge_pdfs"
                    | "split_pdf"
                    | "rotate_pdf_pages"
                    | "encrypt_pdf"
                    | "decrypt_pdf"
                    | "stamp_pdf"
                    | "add_pdf_watermark"
                    | "fill_pdf_form"
                    | "replace_pdf_text"
                    | "redraw_pdf_page"
            );
            let idempotent = !matches!(name, "encrypt_pdf" | "redraw_pdf_page");
            tool["annotations"] = json!({
                "readOnlyHint": !editing,
                "destructiveHint": editing,
                "idempotentHint": idempotent,
                "openWorldHint": matches!(name, "parse_pdf" | "redraw_pdf_page"),
            });
        }
    }
    list
}

/// Outcome of one dispatched tool call (before JSON-RPC wrapping).
enum ToolOutcome {
    Text(Result<String, String>),
    Image(Result<String, String>),
    UnknownTool,
}

async fn run_tool_call(name: &str, args: &Value) -> ToolOutcome {
    match name {
        "render_pdf_region" => ToolOutcome::Image(tool_render_pdf_region(args).await),
        "parse_pdf" => ToolOutcome::Text(tool_parse_pdf(args).await),
        "inspect_pdf_layout" => ToolOutcome::Text(tool_inspect_pdf_layout(args).await),
        "extract_pdf_tables" => ToolOutcome::Text(tool_extract_pdf_tables(args).await),
        "get_pdf_toc" => ToolOutcome::Text(tool_get_pdf_toc(args).await),
        "search_pdf_chunks" => ToolOutcome::Text(tool_search_pdf_chunks(args).await),
        "read_pdf_page_range" => ToolOutcome::Text(tool_read_pdf_page_range(args).await),
        "extract_pdf_schema" => ToolOutcome::Text(tool_extract_pdf_schema(args).await),
        "diff_pdfs" => ToolOutcome::Text(tool_diff_pdfs(args).await),
        "extract_pdf_annotations_and_forms" => {
            ToolOutcome::Text(tool_extract_pdf_annotations_and_forms(args).await)
        }
        "merge_pdfs" => ToolOutcome::Text(tool_merge_pdfs(args).await),
        "split_pdf" => ToolOutcome::Text(tool_split_pdf(args).await),
        "rotate_pdf_pages" => ToolOutcome::Text(tool_rotate_pdf_pages(args).await),
        "encrypt_pdf" => ToolOutcome::Text(tool_encrypt_pdf(args).await),
        "decrypt_pdf" => ToolOutcome::Text(tool_decrypt_pdf(args).await),
        "stamp_pdf" => ToolOutcome::Text(tool_stamp_pdf(args).await),
        "add_pdf_watermark" => ToolOutcome::Text(tool_add_pdf_watermark(args).await),
        "list_pdf_form_fields" => ToolOutcome::Text(tool_list_pdf_form_fields(args).await),
        "fill_pdf_form" => ToolOutcome::Text(tool_fill_pdf_form(args).await),
        "replace_pdf_text" => ToolOutcome::Text(tool_replace_pdf_text(args).await),
        "redraw_pdf_page" => ToolOutcome::Text(tool_redraw_pdf_page(args).await),
        _ => ToolOutcome::UnknownTool,
    }
}

/// Extract a human-readable message from a panic payload.
fn panic_payload_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(text) = payload.downcast_ref::<&str>() {
        (*text).to_string()
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else {
        "unknown panic".to_string()
    }
}

/// Future wrapper that converts a panic raised while polling the inner
/// future into a normal `Err` carrying the panic payload. (A plain
/// `tokio::spawn` cannot be used here: some tool futures are not `Send`
/// under workspace feature unification, e.g. `redraw_pdf_page` captures a
/// canvas closure that is not `Sync`.) The inner future is dropped after
/// the panic, never polled again.
struct PanicIsolated<F> {
    inner: Pin<Box<F>>,
}

impl<F> PanicIsolated<F> {
    fn new(future: F) -> Self {
        Self {
            inner: Box::pin(future),
        }
    }
}

impl<F: Future> Future for PanicIsolated<F> {
    type Output = Result<F::Output, Box<dyn std::any::Any + Send>>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let inner = self.as_mut().get_mut().inner.as_mut();
        match std::panic::catch_unwind(AssertUnwindSafe(|| inner.poll(cx))) {
            Ok(poll) => poll.map(Ok),
            Err(payload) => Poll::Ready(Err(payload)),
        }
    }
}

async fn tools_call(id: Value, params: Option<&Value>) -> Value {
    let name = params
        .and_then(|p| p.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let args = params
        .and_then(|p| p.get("arguments"))
        .cloned()
        .unwrap_or(Value::Null);
    // Isolate every tool call: downstream parsers (lopdf) can panic on
    // crafted PDFs (e.g. an inline image with no colour space unwraps in
    // its content decoder). A panic must become a normal tool error,
    // never a dead stdio server with no JSON-RPC reply.
    let outcome = PanicIsolated::new(run_tool_call(&name, &args)).await;
    match outcome {
        Ok(ToolOutcome::Text(Ok(text))) => success_response(id, text_content(text, false)),
        Ok(ToolOutcome::Text(Err(text))) | Ok(ToolOutcome::Image(Err(text))) => {
            success_response(id, text_content(text, true))
        }
        Ok(ToolOutcome::Image(Ok(b64))) => success_response(
            id,
            json!({"content": [{"type": "image", "data": b64, "mimeType": "image/webp"}]}),
        ),
        Ok(ToolOutcome::UnknownTool) => error_response(id, -32602, "Unknown tool"),
        Err(payload) => {
            let message = panic_payload_message(payload);
            success_response(
                id,
                text_content(
                    format!(
                        "tool '{name}' panicked while processing its input: {message} \
                         (the server remains alive)"
                    ),
                    true,
                ),
            )
        }
    }
}

fn arg_path(args: &Value) -> Result<String, String> {
    args.get("path")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| "missing required argument: path".to_string())
}

fn arg_bool(args: &Value, key: &str) -> bool {
    args.get(key).and_then(Value::as_bool).unwrap_or(false)
}

/// JSON kind name for error messages (`"object"`, `"array"`, ...).
fn json_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// Optional page-selection argument (`page`/`pages`): accepts an integer
/// page number or a 1-based range string (`"1-3,7"`); absent/`null` means
/// "all pages" (`None`). Any other JSON type (object, array, boolean,
/// non-integer number) is an error naming the argument — never a silent
/// fallback to all pages.
fn arg_page_range(args: &Value, key: &str) -> Result<Option<String>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(spec)) => Ok(Some(spec.clone())),
        Some(value) if value.as_u64().is_some() => Ok(value.as_u64().map(|n| n.to_string())),
        Some(value) if value.as_i64().is_some() => Ok(value.as_i64().map(|n| n.to_string())),
        Some(value) => Err(format!(
            "argument {key} must be a page number (integer) or a page-range \
             string such as \"1-3,7\", got {}",
            json_kind(value)
        )),
    }
}

/// First present (non-`null`) of `keys` parsed via [`arg_page_range`].
fn arg_page_range_from(args: &Value, keys: &[&str]) -> Result<Option<String>, String> {
    for key in keys {
        if args.get(key).is_some_and(|value| !value.is_null()) {
            return arg_page_range(args, key);
        }
    }
    Ok(None)
}

/// A single page-number value: an integer or an integer string.
fn page_number_value(value: &Value, key: &str) -> Result<usize, String> {
    if let Some(page) = value.as_u64() {
        usize::try_from(page)
            .map_err(|_| format!("argument {key} must be a positive integer page number"))
    } else if let Some(text) = value.as_str() {
        text.trim()
            .parse::<usize>()
            .map_err(|_| format!("argument {key} must be a positive integer page number"))
    } else {
        Err(format!(
            "argument {key} must be a positive integer page number, got {}",
            json_kind(value)
        ))
    }
}

/// Optional single-page argument with a default when absent/`null`;
/// a present value of any other type errors instead of defaulting.
fn arg_page_number(args: &Value, key: &str, default: usize) -> Result<usize, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(value) => page_number_value(value, key),
    }
}

fn read_pdf(path: &str) -> Result<Vec<u8>, String> {
    std::fs::read(path).map_err(|e| format!("read {path}: {e}"))
}

/// Parsed-document cache size (distinct PDFs held in memory).
const DOC_CACHE_CAP: usize = 16;

struct CachedDoc {
    mtime: SystemTime,
    doc: Arc<ParsedDocument>,
}

static DOC_CACHE: OnceLock<Mutex<LruCache<PathBuf, CachedDoc>>> = OnceLock::new();

fn doc_cache() -> &'static Mutex<LruCache<PathBuf, CachedDoc>> {
    DOC_CACHE.get_or_init(|| {
        Mutex::new(LruCache::new(
            NonZeroUsize::new(DOC_CACHE_CAP).expect("nonzero cache cap"),
        ))
    })
}

/// Parse once per (path, mtime); shared by the inspection tools.
///
/// Always assembles with [`NoVlmProvider`] (fast path + raw-text
/// fallbacks): deterministic, offline, and keyed purely by path+mtime.
/// `parse_pdf` keeps its own direct assembly (VLM options would poison
/// a shared key).
async fn cached_document(path: &str) -> Result<Arc<ParsedDocument>, String> {
    let fs_path = PathBuf::from(path);
    let mtime = std::fs::metadata(&fs_path)
        .and_then(|m| m.modified())
        .map_err(|e| format!("stat {path}: {e}"))?;
    {
        let mut cache = doc_cache().lock().await;
        if let Some(hit) = cache.get(&fs_path) {
            if hit.mtime == mtime {
                return Ok(Arc::clone(&hit.doc));
            }
        }
    }
    let bytes = read_pdf(path)?;
    let config = ParserConfig::default();
    let doc = assembler::assemble_document(&bytes, path, &config, Arc::new(NoVlmProvider))
        .await
        .map_err(|e| e.to_string())?;
    let doc = Arc::new(doc);
    let _ = doc_cache().lock().await.put(
        fs_path,
        CachedDoc {
            mtime,
            doc: Arc::clone(&doc),
        },
    );
    Ok(doc)
}

/// BM25-ranked chunk indices (highest first) with an exact-phrase boost.
fn bm25_rank(chunks: &[GroundedChunk], query: &str, top_k: usize) -> Vec<(usize, f32)> {
    search::bm25_rank(chunks, query, top_k)
}

struct TocHeading {
    level: u8,
    title: String,
    page: usize,
    chunk_id: String,
}

/// Parse a `#`-style heading from chunk markdown (level clamped H1..H4).
fn parse_heading(markdown: &str) -> Option<(u8, String)> {
    let line = markdown.lines().next()?.trim();
    let hashes = line.chars().take_while(|&c| c == '#').count();
    if hashes == 0 || hashes > 6 {
        return None;
    }
    let title = line[hashes..].trim().to_string();
    if title.is_empty() {
        return None;
    }
    Some((hashes.min(4) as u8, title))
}

/// Nest a flat heading list into a children-tree outline.
fn nest_headings(headings: Vec<TocHeading>) -> Vec<Value> {
    let mut root: Vec<Value> = Vec::new();
    let mut stack: Vec<(u8, Vec<usize>)> = Vec::new();
    for h in &headings {
        while stack.last().is_some_and(|(level, _)| *level >= h.level) {
            stack.pop();
        }
        let item = json!({
            "level": h.level,
            "title": h.title,
            "page": h.page,
            "chunk_id": h.chunk_id,
            "children": [],
        });
        match stack.last() {
            Some((_, path)) => {
                let mut target = &mut root;
                for &i in path {
                    target = target[i]["children"]
                        .as_array_mut()
                        .expect("children array");
                }
                target.push(item);
                let mut new_path = path.clone();
                new_path.push(target.len() - 1);
                stack.push((h.level, new_path));
            }
            None => {
                root.push(item);
                stack.push((h.level, vec![root.len() - 1]));
            }
        }
    }
    root
}

async fn tool_parse_pdf(args: &Value) -> Result<String, String> {
    let path = arg_path(args)?;
    let bytes = read_pdf(&path)?;
    let mut config = ParserConfig::default();
    if let Some(url) = args.get("vlm_url").and_then(Value::as_str) {
        config.vlm.url = Some(url.to_string());
    }
    // Explicit `ocr` wins over RAZORPDF_OCR; invalid values are a tool
    // error naming the value, never a silent fallback.
    let ocr_arg = match args.get("ocr") {
        None => None,
        Some(value) => Some(
            value
                .as_str()
                .ok_or_else(|| "ocr must be a string: 'none' or 'tesseract'".to_string())?,
        ),
    };
    config.vlm.ocr = OcrMode::resolve(ocr_arg)?;
    let doc = if arg_bool(args, "mock_vlm") {
        assembler::assemble_document(&bytes, &path, &config, Arc::new(MockVlmProvider::new()))
            .await
            .map_err(|e| e.to_string())?
    } else if config.vlm.ocr.is_tesseract() {
        // OCR is fully local: it takes precedence over vlm_url.
        assembler::assemble_document(
            &bytes,
            &path,
            &config,
            Arc::new(TesseractProvider::from_config(&config.vlm)),
        )
        .await
        .map_err(|e| e.to_string())?
    } else if config.vlm.url.is_some() || std::env::var("RAZORPDF_VLM_URL").is_ok() {
        let http = HttpVlmProvider::new(config.vlm.clone()).map_err(|e| e.to_string())?;
        assembler::assemble_document(&bytes, &path, &config, Arc::new(http))
            .await
            .map_err(|e| e.to_string())?
    } else {
        assembler::assemble_document(&bytes, &path, &config, Arc::new(NoVlmProvider))
            .await
            .map_err(|e| e.to_string())?
    };
    serde_json::to_string_pretty(&json!({
        "source_path": doc.source_path,
        "total_pages": doc.total_pages,
        "fast_path_pages": doc.fast_path_pages,
        "vlm_fallback_regions": doc.vlm_fallback_regions,
        "elapsed_ms": doc.elapsed_ms,
        "markdown": doc.markdown,
        "chunks": doc.chunks,
    }))
    .map_err(|e| e.to_string())
}

async fn tool_inspect_pdf_layout(args: &Value) -> Result<String, String> {
    let path = arg_path(args)?;
    let bytes = read_pdf(&path)?;
    let config = ParserConfig::default();
    let pages = extractor::extract_document(&bytes, &path).map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for page in &pages {
        let lines =
            geometry::merge_spans_to_lines_with_threshold(&page.spans, config.line_merge_overlap)
                .map_err(|e| e.to_string())?;
        let median_font = geometry::body_font_size(&lines);
        let tables = geometry::detect_all_tables(
            &page.vectors,
            &page.spans,
            &lines,
            median_font,
            &page.filled_rects,
        );
        let verdict = triage::score_page(page, &config).map_err(|e| e.to_string())?;
        out.push(json!({
            "page_index": page.page_index,
            "width": page.width,
            "height": page.height,
            "spans": page.spans.len(),
            "vectors": page.vectors.len(),
            "lines": lines.len(),
            "tables": tables.len(),
            "median_font_size": geometry::median_font_size(&lines),
            "complexity_score": verdict.score,
            "verdict": if verdict.fallback_regions.is_empty() { "fast" } else { "vlm" },
            "fallback_regions": verdict.fallback_regions.iter().map(|r| json!({
                "reason": format!("{:?}", r.reason),
                "score": r.score,
                "bbox": r.content_bbox,
            })).collect::<Vec<_>>(),
        }));
    }
    serde_json::to_string_pretty(&json!({"source_path": path, "pages": out}))
        .map_err(|e| e.to_string())
}

async fn tool_extract_pdf_tables(args: &Value) -> Result<String, String> {
    use razorpdf_core::vlm::{cropper, VlmProvider, VlmRequest};

    let path = arg_path(args)?;
    let bytes = read_pdf(&path)?;
    let config = ParserConfig::default();
    let pages = extractor::extract_document(&bytes, &path).map_err(|e| e.to_string())?;
    let use_mock = arg_bool(args, "mock_vlm");
    let mock = MockVlmProvider::new();
    let mut tables_out = Vec::new();

    for page in &pages {
        let lines =
            geometry::merge_spans_to_lines_with_threshold(&page.spans, config.line_merge_overlap)
                .map_err(|e| e.to_string())?;
        let median_font = geometry::body_font_size(&lines);
        for table in geometry::detect_all_tables(
            &page.vectors,
            &page.spans,
            &lines,
            median_font,
            &page.filled_rects,
        ) {
            tables_out.push(json!({
                "page_index": page.page_index,
                "bbox": table.bbox,
                "source": "deterministic",
                "method": table.source.as_str(),
                "rows": table.rows,
                "has_header": table.has_header,
                "markdown": geometry::table_grid::detected_table_to_markdown(&table),
            }));
        }
        let verdict = triage::score_page(page, &config).map_err(|e| e.to_string())?;
        let needs_canvas = use_mock
            && verdict.fallback_regions.iter().any(|r| {
                matches!(
                    r.reason,
                    razorpdf_core::TriageReason::BorderlessIrregularTable
                        | razorpdf_core::TriageReason::OverlappingSpans
                )
            });
        let mut canvas = None;
        if needs_canvas {
            canvas = Some(cropper::render_synthetic_canvas(
                page,
                config.vlm.render_dpi,
            ));
        }
        for region in &verdict.fallback_regions {
            let is_table = matches!(
                region.reason,
                razorpdf_core::TriageReason::BorderlessIrregularTable
                    | razorpdf_core::TriageReason::OverlappingSpans
            );
            if !is_table {
                continue;
            }
            if use_mock {
                // Defensive: canvas is Some whenever needs_canvas held, but a
                // mock region must never panic the server if that drifts.
                let Some(canvas) = canvas.as_ref() else {
                    // Currently unreachable (canvas is Some whenever a mock
                    // table region exists), but if that invariant ever
                    // drifts, keep the array shape with an explicit
                    // unresolved marker instead of silently dropping the entry.
                    tables_out.push(json!({
                        "page_index": page.page_index,
                        "bbox": region.content_bbox,
                        "source": "unresolved",
                        "rows": Value::Null,
                        "has_header": Value::Null,
                        "markdown": Value::Null,
                        "raw_text": region_raw_text(page, region.content_bbox),
                    }));
                    continue;
                };
                let uri = cropper::crop_region_to_data_uri(
                    canvas,
                    &region.bbox,
                    page.width,
                    page.height,
                    config.vlm.webp_quality,
                )
                .map_err(|e| e.to_string())?;
                let response = mock
                    .complete_region(&VlmRequest {
                        image_data_uri: uri,
                        page_index: page.page_index,
                        region: region.content_bbox,
                        reason: region.reason,
                    })
                    .await
                    .map_err(|e| e.to_string())?;
                tables_out.push(json!({
                    "page_index": page.page_index,
                    "bbox": region.content_bbox,
                    "source": "vlm",
                    "rows": Value::Null,
                    "has_header": Value::Null,
                    "markdown": response.markdown,
                }));
            } else {
                let raw = region_raw_text(page, region.content_bbox);
                tables_out.push(json!({
                    "page_index": page.page_index,
                    "bbox": region.content_bbox,
                    "source": "unresolved",
                    "rows": Value::Null,
                    "has_header": Value::Null,
                    "markdown": Value::Null,
                    "raw_text": raw,
                }));
            }
        }
    }
    serde_json::to_string_pretty(&json!({"source_path": path, "tables": tables_out}))
        .map_err(|e| e.to_string())
}

async fn tool_get_pdf_toc(args: &Value) -> Result<String, String> {
    let path = arg_path(args)?;
    let doc = cached_document(&path).await?;
    let headings: Vec<TocHeading> = doc
        .chunks
        .iter()
        .filter_map(|c| {
            parse_heading(&c.markdown).map(|(level, title)| TocHeading {
                level,
                title,
                page: c.page_index + 1,
                chunk_id: c.chunk_id.clone(),
            })
        })
        .collect();
    let toc = nest_headings(headings);
    let bytes = read_pdf(&path)?;
    let config = ParserConfig::default();
    let pages = extractor::extract_document(&bytes, &path).map_err(|e| e.to_string())?;
    let mut page_scores = Vec::new();
    for page in &pages {
        let verdict = triage::score_page(page, &config).map_err(|e| e.to_string())?;
        page_scores.push(json!({
            "page": page.page_index + 1,
            "score": verdict.score,
            "verdict": if verdict.fallback_regions.is_empty() { "fast" } else { "vlm" },
        }));
    }
    serde_json::to_string_pretty(&json!({
        "source_path": doc.source_path.clone(),
        "total_pages": doc.total_pages,
        "fast_path_pages": doc.fast_path_pages,
        "vlm_fallback_regions": doc.vlm_fallback_regions,
        "elapsed_ms": doc.elapsed_ms,
        "toc": toc,
        "page_scores": page_scores,
    }))
    .map_err(|e| e.to_string())
}

async fn tool_search_pdf_chunks(args: &Value) -> Result<String, String> {
    let path = arg_path(args)?;
    let query = args
        .get("query")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if query.trim().is_empty() {
        return Err("missing required argument: query".to_string());
    }
    let top_k = args
        .get("top_k")
        .and_then(Value::as_u64)
        .unwrap_or(5)
        .clamp(1, 100) as usize;
    let doc = cached_document(&path).await?;
    let hits: Vec<Value> = bm25_rank(&doc.chunks, &query, top_k)
        .into_iter()
        .map(|(i, score)| {
            let chunk = &doc.chunks[i];
            json!({
                "chunk_id": chunk.chunk_id,
                "page": chunk.page_index + 1,
                "bbox": chunk.bbox,
                "section_path": chunk.breadcrumb,
                "score": score,
                "markdown": chunk.markdown,
            })
        })
        .collect();
    serde_json::to_string_pretty(&json!({
        "source_path": doc.source_path.clone(),
        "query": query,
        "top_k": top_k,
        "hits": hits,
    }))
    .map_err(|e| e.to_string())
}

async fn tool_read_pdf_page_range(args: &Value) -> Result<String, String> {
    let path = arg_path(args)?;
    let doc = cached_document(&path).await?;
    let total = doc.total_pages;
    let start = arg_page_number(args, "start_page", 1)?.max(1);
    let end = arg_page_number(args, "end_page", total)?.max(1);
    if start > end {
        return Err(format!("start_page {start} exceeds end_page {end}"));
    }
    if start > total {
        return Err(format!("start_page {start} out of range (1..={total})"));
    }
    let end = end.min(total);
    let (lo, hi) = (start - 1, end);
    let chunks: Vec<&GroundedChunk> = doc
        .chunks
        .iter()
        .filter(|c| c.page_index >= lo && c.page_index < hi)
        .collect();
    let markdown = chunks
        .iter()
        .map(|c| c.markdown.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    serde_json::to_string_pretty(&json!({
        "source_path": doc.source_path.clone(),
        "start_page": start,
        "end_page": end,
        "total_pages": total,
        "markdown": markdown,
        "chunks": chunks,
    }))
    .map_err(|e| e.to_string())
}

fn parse_bbox_arg(value: Option<&Value>) -> Result<BBox, String> {
    let nums = value
        .and_then(Value::as_array)
        .ok_or_else(|| "missing required argument: bbox [x0, y0, x1, y1]".to_string())?;
    if nums.len() != 4 {
        return Err("bbox must be [x0, y0, x1, y1]".to_string());
    }
    let mut coords = [0.0f32; 4];
    for (i, v) in nums.iter().enumerate() {
        coords[i] =
            v.as_f64()
                .ok_or_else(|| "bbox coordinates must be numbers".to_string())? as f32;
    }
    if coords[0] >= coords[2] || coords[1] >= coords[3] {
        return Err("bbox must satisfy x0 < x1 and y0 < y1".to_string());
    }
    Ok(BBox::new(coords[0], coords[1], coords[2], coords[3]))
}

/// Padded context (points) around render_pdf_region crops.
const RENDER_PADDING_PT: f32 = 20.0;

async fn tool_render_pdf_region(args: &Value) -> Result<String, String> {
    use base64::Engine as _;
    use razorpdf_core::vlm::cropper;

    let path = arg_path(args)?;
    let page_no = arg_page_number(args, "page", 1)?;
    if page_no == 0 {
        return Err("page must be a positive integer".to_string());
    }
    let bbox = parse_bbox_arg(args.get("bbox"))?;
    let highlight = args
        .get("highlight")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let bytes = read_pdf(&path)?;
    let config = ParserConfig::default();
    let pages = extractor::extract_document(&bytes, &path).map_err(|e| e.to_string())?;
    let page = pages
        .get(page_no - 1)
        .ok_or_else(|| format!("page {page_no} out of range (1..={})", pages.len()))?;
    let canvas = cropper::render_synthetic_canvas(page, config.vlm.render_dpi);
    let webp = if highlight {
        cropper::render_citation_overlay(
            &canvas,
            page.width,
            page.height,
            &bbox,
            RENDER_PADDING_PT,
            config.vlm.webp_quality,
        )
    } else {
        cropper::crop_region_to_webp(
            &canvas,
            &bbox,
            page.width,
            page.height,
            config.vlm.webp_quality,
        )
    }
    .map_err(|e| e.to_string())?;
    Ok(base64::engine::general_purpose::STANDARD.encode(&webp))
}

/// Raw span texts inside a bbox, in reading-ish order.
fn region_raw_text(page: &razorpdf_core::RawPageElements, content: razorpdf_core::BBox) -> String {
    let mut hits: Vec<&razorpdf_core::TextSpan> = page
        .spans
        .iter()
        .filter(|s| {
            let (cx, cy) = s.bbox.centroid();
            content.contains_point(cx, cy)
        })
        .collect();
    hits.sort_by(|a, b| {
        a.bbox
            .y0
            .partial_cmp(&b.bbox.y0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                a.bbox
                    .x0
                    .partial_cmp(&b.bbox.x0)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
    });
    hits.iter()
        .map(|s| s.text.trim())
        .collect::<Vec<_>>()
        .join(" ")
}

async fn tool_extract_pdf_schema(args: &Value) -> Result<String, String> {
    let path = arg_path(args)?;
    let schema = args
        .get("schema")
        .filter(|s| s.is_object())
        .ok_or_else(|| "missing required argument: schema (JSON object)".to_string())?;
    let doc = cached_document(&path).await?;
    let result = extractor::extract_with_schema(&doc, schema).map_err(|e| e.to_string())?;
    serde_json::to_string_pretty(&result).map_err(|e| e.to_string())
}

async fn tool_diff_pdfs(args: &Value) -> Result<String, String> {
    let old_path = args
        .get("old_path")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing required argument: old_path".to_string())?;
    let new_path = args
        .get("new_path")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing required argument: new_path".to_string())?;
    let old_doc = cached_document(old_path).await?;
    let new_doc = cached_document(new_path).await?;
    let diff = emitter::diff_documents(&old_doc, &new_doc);
    let markdown_diff = emitter::to_markdown_diff(&diff);
    let mut value = serde_json::to_value(&diff).map_err(|e| e.to_string())?;
    value["markdown_diff"] = Value::String(markdown_diff);
    serde_json::to_string_pretty(&value).map_err(|e| e.to_string())
}

async fn tool_extract_pdf_annotations_and_forms(args: &Value) -> Result<String, String> {
    let path = arg_path(args)?;
    let doc = cached_document(&path).await?;
    // Links live on raw pages (assembler only borrows them for anchors).
    let bytes = read_pdf(&path)?;
    let pages = extractor::extract_document(&bytes, &path).map_err(|e| e.to_string())?;
    let mut links = Vec::new();
    for page in &pages {
        for link in &page.link_annotations {
            links.push(json!({
                "page": page.page_index + 1,
                "bbox": link.bbox,
                "uri": link.uri,
            }));
        }
    }
    serde_json::to_string_pretty(&json!({
        "source_path": doc.source_path.clone(),
        "links": links,
        "form_fields": doc.form_fields,
        "footnotes": doc.footnotes,
    }))
    .map_err(|e| e.to_string())
}

/// Required string argument (never used for passwords in messages).
fn arg_string(args: &Value, key: &str) -> Result<String, String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| format!("missing required argument: {key}"))
}

/// Required output-path argument.
fn arg_output(args: &Value) -> Result<PathBuf, String> {
    Ok(PathBuf::from(arg_string(args, "output")?))
}

async fn tool_merge_pdfs(args: &Value) -> Result<String, String> {
    let raw = args
        .get("paths")
        .or_else(|| args.get("inputs"))
        .and_then(Value::as_array)
        .ok_or_else(|| "missing required argument: paths (array of PDF paths)".to_string())?;
    let mut paths: Vec<PathBuf> = Vec::with_capacity(raw.len());
    for item in raw {
        let item = item
            .as_str()
            .ok_or_else(|| "paths entries must be strings".to_string())?;
        paths.push(PathBuf::from(item));
    }
    if paths.is_empty() {
        return Err("paths must name at least one PDF".to_string());
    }
    let output = arg_output(args)?;
    let report = razorpdf_edit::merge(&paths, &output, arg_bool(args, "bookmarks"))
        .map_err(|e| e.to_string())?;
    serde_json::to_string_pretty(&report).map_err(|e| e.to_string())
}

async fn tool_split_pdf(args: &Value) -> Result<String, String> {
    let path = PathBuf::from(arg_path(args)?);
    let ranges = arg_string(args, "ranges")?;
    let output = arg_output(args)?;
    let rotate = match args.get("rotate").or_else(|| args.get("rotate_degrees")) {
        None => None,
        Some(v) => Some(
            v.as_i64()
                .ok_or_else(|| "rotate must be an integer number of degrees".to_string())?
                // Range-checked by razorpdf-edit (90/180/270 only).
                .clamp(i32::MIN as i64, i32::MAX as i64) as i32,
        ),
    };
    let report =
        razorpdf_edit::split(&path, &ranges, &output, rotate).map_err(|e| e.to_string())?;
    serde_json::to_string_pretty(&report).map_err(|e| e.to_string())
}

async fn tool_rotate_pdf_pages(args: &Value) -> Result<String, String> {
    let path = PathBuf::from(arg_path(args)?);
    let output = arg_output(args)?;
    let degrees = args
        .get("degrees")
        .and_then(Value::as_i64)
        .ok_or_else(|| "missing required argument: degrees (90, 180 or 270)".to_string())?
        .clamp(i32::MIN as i64, i32::MAX as i64) as i32;
    let pages = arg_page_range_from(args, &["pages", "page"])?;
    let report = razorpdf_edit::rotate(&path, pages.as_deref(), degrees, &output)
        .map_err(|e| e.to_string())?;
    serde_json::to_string_pretty(&report).map_err(|e| e.to_string())
}

async fn tool_encrypt_pdf(args: &Value) -> Result<String, String> {
    let path = PathBuf::from(arg_path(args)?);
    let output = arg_output(args)?;
    let user_password = match args.get("user_password") {
        None | Some(Value::Null) => {
            return Err("missing required argument: user_password".to_string());
        }
        Some(Value::String(password)) => password.as_str(),
        Some(value) => {
            return Err(format!(
                "argument user_password must be a string password, got {}",
                json_kind(value)
            ));
        }
    };
    // A present but non-string owner_password is an error, never a silent
    // fallback to the user password.
    let owner_password = match args.get("owner_password") {
        None | Some(Value::Null) => user_password.to_string(),
        Some(Value::String(password)) => password.clone(),
        Some(value) => {
            return Err(format!(
                "argument owner_password must be a string password, got {}",
                json_kind(value)
            ));
        }
    };
    razorpdf_edit::encrypt(&path, &output, user_password, &owner_password)
        .map_err(|e| e.to_string())?;
    serde_json::to_string_pretty(&json!({"output": output})).map_err(|e| e.to_string())
}

async fn tool_decrypt_pdf(args: &Value) -> Result<String, String> {
    let path = PathBuf::from(arg_path(args)?);
    let output = arg_output(args)?;
    let password = args
        .get("password")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing required argument: password".to_string())?;
    razorpdf_edit::decrypt(&path, &output, password).map_err(|e| e.to_string())?;
    serde_json::to_string_pretty(&json!({"output": output})).map_err(|e| e.to_string())
}

fn arg_f64(args: &Value, key: &str, default: f64) -> Result<f64, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(value) => value
            .as_f64()
            .filter(|v| v.is_finite())
            .ok_or_else(|| format!("argument {key} must be a finite number")),
    }
}

fn arg_color(args: &Value) -> Result<[f32; 3], String> {
    arg_color_keyed(args, "color")
}

fn arg_color_keyed(args: &Value, key: &str) -> Result<[f32; 3], String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok([0.0, 0.0, 0.0]),
        Some(Value::String(spec)) => crate::commands::parse_color(spec).map_err(|e| e.to_string()),
        Some(Value::Array(items)) => {
            if items.len() != 3 {
                return Err("color array must be [r, g, b]".to_string());
            }
            let mut rgb = [0f32; 3];
            for (i, item) in items.iter().enumerate() {
                let value = item
                    .as_f64()
                    .filter(|v| v.is_finite() && (0.0..=1.0).contains(v))
                    .ok_or_else(|| "color components must be numbers in 0..=1".to_string())?;
                rgb[i] = value as f32;
            }
            Ok(rgb)
        }
        Some(_) => Err(format!(
            "{key} must be an [r, g, b] array or a \"r,g,b\"/#RRGGBB string"
        )),
    }
}

async fn tool_stamp_pdf(args: &Value) -> Result<String, String> {
    let path = PathBuf::from(arg_path(args)?);
    let output = arg_output(args)?;
    let page = arg_page_range_from(args, &["page", "pages"])?;
    let x = arg_f64(args, "x", 72.0)?;
    let y = arg_f64(args, "y", 72.0)?;
    let opacity = arg_f64(args, "opacity", 1.0)?;
    let text = args.get("text").and_then(Value::as_str);
    let image = args.get("image").and_then(Value::as_str);
    let report = match (text, image) {
        (Some(_), Some(_)) => {
            return Err("exactly one of text or image is required, not both".to_string());
        }
        (None, None) => {
            return Err("exactly one of text or image is required".to_string());
        }
        (Some(text), None) => razorpdf_edit::stamp_text(
            &path,
            &output,
            page.as_deref(),
            text,
            x,
            y,
            arg_f64(args, "font_size", 24.0)?,
            arg_f64(args, "rotation", 0.0)?,
            opacity,
            arg_color(args)?,
            args.get("font")
                .and_then(Value::as_str)
                .unwrap_or("Helvetica"),
        )
        .map_err(|e| e.to_string())?,
        (None, Some(image)) => razorpdf_edit::stamp_image(
            &path,
            &output,
            page.as_deref(),
            &PathBuf::from(image),
            x,
            y,
            arg_f64(args, "width", 200.0)?,
            arg_f64(args, "height", 100.0)?,
            opacity,
        )
        .map_err(|e| e.to_string())?,
    };
    serde_json::to_string_pretty(&report).map_err(|e| e.to_string())
}

async fn tool_add_pdf_watermark(args: &Value) -> Result<String, String> {
    let path = PathBuf::from(arg_path(args)?);
    let output = arg_output(args)?;
    let stamp = PathBuf::from(
        args.get("stamp_pdf")
            .or_else(|| args.get("stamp"))
            .and_then(Value::as_str)
            .ok_or_else(|| "missing required argument: stamp_pdf".to_string())?,
    );
    let report = razorpdf_edit::watermark(&path, &output, &stamp, arg_bool(args, "under"))
        .map_err(|e| e.to_string())?;
    serde_json::to_string_pretty(&report).map_err(|e| e.to_string())
}

async fn tool_list_pdf_form_fields(args: &Value) -> Result<String, String> {
    let path = PathBuf::from(arg_path(args)?);
    let fields = razorpdf_edit::list_fields(&path).map_err(|e| e.to_string())?;
    serde_json::to_string_pretty(&json!({"path": path, "fields": fields}))
        .map_err(|e| e.to_string())
}

async fn tool_fill_pdf_form(args: &Value) -> Result<String, String> {
    let path = PathBuf::from(arg_path(args)?);
    let output = arg_output(args)?;
    let raw = args
        .get("values")
        .and_then(Value::as_object)
        .ok_or_else(|| "missing required argument: values (object of field values)".to_string())?;
    let mut values = std::collections::BTreeMap::new();
    for (name, value) in raw {
        let converted = match value {
            Value::String(text) => razorpdf_edit::FieldValue::Text(text.clone()),
            Value::Bool(flag) => razorpdf_edit::FieldValue::Bool(*flag),
            _ => {
                return Err(format!(
                    "invalid value for field '{name}': expected a string or boolean"
                ));
            }
        };
        values.insert(name.clone(), converted);
    }
    let count = values.len();
    let flatten = arg_bool(args, "flatten");
    let report = razorpdf_edit::fill_form_with_report(&path, &output, &values, flatten)
        .map_err(|e| e.to_string())?;
    serde_json::to_string_pretty(&json!({
        "output": output,
        "flatten": flatten,
        "filled": count,
        "hidden_skipped": report.hidden_skipped,
        "unflattenable": report.unflattenable,
    }))
    .map_err(|e| e.to_string())
}

async fn tool_replace_pdf_text(args: &Value) -> Result<String, String> {
    let path = PathBuf::from(arg_path(args)?);
    let output = arg_output(args)?;
    let raw = args
        .get("rules")
        .and_then(Value::as_array)
        .ok_or_else(|| "missing required argument: rules (array)".to_string())?;
    if raw.is_empty() {
        return Err("rules must name at least one rule".to_string());
    }
    let mut rules = Vec::with_capacity(raw.len());
    for item in raw {
        let rule = match item {
            Value::String(spec) => {
                crate::commands::parse_text_rule(spec).map_err(|e| e.to_string())?
            }
            Value::Object(obj) => {
                let find = obj
                    .get("find")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "rule object missing string 'find'".to_string())?;
                let replace = obj.get("replace").and_then(Value::as_str).unwrap_or("");
                if find.is_empty() {
                    return Err("rule object 'find' must not be empty".to_string());
                }
                razorpdf_edit::TextRule {
                    find: find.to_string(),
                    replace: replace.to_string(),
                }
            }
            _ => {
                return Err(
                    "rules entries must be \"find=>replace\" strings or {find, replace} objects"
                        .to_string(),
                );
            }
        };
        rules.push(rule);
    }
    let page = arg_page_range_from(args, &["page", "pages"])?;
    let font_size = match args.get("font_size") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_f64()
                .filter(|v| v.is_finite())
                .ok_or_else(|| "font_size must be a finite number".to_string())?,
        ),
    };
    let fill = match args.get("fill") {
        None | Some(Value::Null) => [1.0, 1.0, 1.0],
        Some(_) => arg_color_keyed(args, "fill")?,
    };
    let text_color = match args.get("text_color") {
        None | Some(Value::Null) => [0.0, 0.0, 0.0],
        Some(_) => arg_color_keyed(args, "text_color")?,
    };
    let options = razorpdf_edit::ReplaceTextOptions {
        fill,
        text_color,
        font_size,
    };
    let report =
        razorpdf_edit::replace_text_with_options(&path, &output, &rules, page.as_deref(), &options)
            .map_err(|e| e.to_string())?;
    serde_json::to_string_pretty(&report).map_err(|e| e.to_string())
}

async fn tool_redraw_pdf_page(args: &Value) -> Result<String, String> {
    let path = PathBuf::from(arg_path(args)?);
    let output = arg_output(args)?;
    let page_value = args
        .get("page")
        .filter(|value| !value.is_null())
        .ok_or_else(|| "missing required argument: page".to_string())?;
    let page = page_number_value(page_value, "page")?;
    if page == 0 {
        return Err("page must be a positive integer".to_string());
    }
    let instruction = arg_string(args, "instruction")?;
    let dpi = match args.get("dpi") {
        None | Some(Value::Null) => 150,
        Some(value) => value
            .as_u64()
            .ok_or_else(|| "dpi must be a positive integer".to_string())?
            as u32,
    };
    let config = razorpdf_edit::RedrawConfig {
        vlm_url: args
            .get("vlm_url")
            .and_then(Value::as_str)
            .map(str::to_string),
        vlm_model: args
            .get("vlm_model")
            .and_then(Value::as_str)
            .map(str::to_string),
        image_response: arg_bool(args, "image_response"),
        ocr: !arg_bool(args, "no_ocr") && args.get("ocr").and_then(Value::as_bool).unwrap_or(true),
        dpi,
        ..razorpdf_edit::RedrawConfig::default()
    };
    let report = razorpdf_edit::redraw_page(&path, &output, page, &instruction, &config)
        .await
        .map_err(|e| e.to_string())?;
    serde_json::to_string_pretty(&report).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn fixture_file(tag: &str, bytes: Vec<u8>) -> String {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("razorpdf-mcp-{tag}-{}-{n}.pdf", std::process::id()));
        std::fs::write(&path, bytes).expect("fixture write");
        path.to_string_lossy().into_owned()
    }

    async fn call_tool(name: &str, args: Value) -> Value {
        tools_call(json!(1), Some(&json!({"name": name, "arguments": args}))).await
    }

    fn result_text(v: &Value) -> &str {
        v.get("result")
            .and_then(|r| r.get("content"))
            .and_then(|c| c.get(0))
            .and_then(|b| b.get("text"))
            .and_then(Value::as_str)
            .expect("text content")
    }

    fn is_error(v: &Value) -> bool {
        v.get("result")
            .and_then(|r| r.get("isError"))
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }

    #[test]
    fn list_advertises_twentyone_tools() {
        let list = tools_list();
        let names: Vec<&str> = list
            .get("tools")
            .and_then(Value::as_array)
            .expect("tools array")
            .iter()
            .filter_map(|t| t.get("name").and_then(Value::as_str))
            .collect();
        assert_eq!(names.len(), 21);
        for expected in [
            "parse_pdf",
            "inspect_pdf_layout",
            "extract_pdf_tables",
            "get_pdf_toc",
            "search_pdf_chunks",
            "read_pdf_page_range",
            "render_pdf_region",
            "extract_pdf_schema",
            "diff_pdfs",
            "extract_pdf_annotations_and_forms",
            "merge_pdfs",
            "split_pdf",
            "rotate_pdf_pages",
            "encrypt_pdf",
            "decrypt_pdf",
            "stamp_pdf",
            "add_pdf_watermark",
            "list_pdf_form_fields",
            "fill_pdf_form",
            "replace_pdf_text",
            "redraw_pdf_page",
        ] {
            assert!(names.contains(&expected), "missing {expected}: {names:?}");
        }
    }

    /// Minimal one-page PDF whose only field is a text widget with
    /// `/F 36` (Print|NoView — hidden for flatten purposes, N14).
    /// Hand-assembled with a computed xref table: this crate has no
    /// lopdf dependency to build fixtures with. (Same builder as the
    /// `commands.rs` test.)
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

    #[tokio::test]
    async fn fill_pdf_form_flatten_reports_hidden_skipped_n14() {
        // N14: the MCP fill result must name hidden fields skipped by
        // flattening — pre-fix the tool discarded the report.
        let src = fixture_file("n14hidden", hidden_field_pdf());
        // Non-vacuity: the fixture really carries the hidden field.
        let before =
            razorpdf_edit::list_fields(std::path::Path::new(&src)).expect("list fixture fields");
        assert_eq!(before.len(), 1, "{before:?}");
        assert_eq!(before[0].name, "SecretField", "{before:?}");

        let output = format!("{src}-filled.pdf");
        let out = call_tool(
            "fill_pdf_form",
            json!({"path": src, "output": output, "values": {"SecretField": "new-value"}, "flatten": true}),
        )
        .await;
        assert!(!is_error(&out), "{}", result_text(&out));
        let parsed: Value = serde_json::from_str(result_text(&out)).expect("result json");
        assert_eq!(
            parsed["hidden_skipped"],
            json!(["SecretField"]),
            "N14: hidden skip must reach the MCP result: {parsed}"
        );
        assert_eq!(parsed["filled"], 1, "{parsed}");
        assert_eq!(parsed["flatten"], true, "{parsed}");
        assert_eq!(
            parsed["unflattenable"],
            json!([]),
            "hidden fixture must not report unflattenable: {parsed}"
        );
        let _ = std::fs::remove_file(format!("{src}-filled.pdf"));
        let _ = std::fs::remove_file(&src);
    }

    #[tokio::test]
    async fn fill_pdf_form_flatten_reports_unflattenable() {
        // D8 residual surface: a valued, visible widget that cannot
        // be drawn (degenerate zero-width /Rect) is KEPT as a live
        // field by flatten and must be named in the MCP result's
        // `unflattenable` — pre-fix the tool discarded it.
        let src = fixture_file(
            "unflat",
            one_widget_pdf("StuckField", "KeepMe99", "[72 620 72 640]", None),
        );
        // Non-vacuity: the fixture really carries the valued field.
        let before =
            razorpdf_edit::list_fields(std::path::Path::new(&src)).expect("list fixture fields");
        assert_eq!(before.len(), 1, "{before:?}");
        assert_eq!(before[0].name, "StuckField", "{before:?}");
        assert_eq!(before[0].value.as_deref(), Some("KeepMe99"), "{before:?}");

        let output = format!("{src}-filled.pdf");
        let out = call_tool(
            "fill_pdf_form",
            json!({"path": src, "output": output, "values": {"StuckField": "KeepMe99"}, "flatten": true}),
        )
        .await;
        assert!(!is_error(&out), "{}", result_text(&out));
        let parsed: Value = serde_json::from_str(result_text(&out)).expect("result json");
        assert_eq!(
            parsed["unflattenable"],
            json!(["StuckField"]),
            "kept valued field must reach the MCP result: {parsed}"
        );
        assert_eq!(parsed["hidden_skipped"], json!([]), "{parsed}");
        // The kept field survives as a live field with its value.
        let kept =
            razorpdf_edit::list_fields(std::path::Path::new(&output)).expect("list flattened");
        assert_eq!(kept.len(), 1, "{kept:?}");
        assert_eq!(kept[0].name, "StuckField", "{kept:?}");
        assert_eq!(kept[0].value.as_deref(), Some("KeepMe99"), "{kept:?}");
        let _ = std::fs::remove_file(&output);
        let _ = std::fs::remove_file(&src);
    }

    #[test]
    fn list_tools_carry_complete_annotations() {
        let list = tools_list();
        let tools = list
            .get("tools")
            .and_then(Value::as_array)
            .expect("tools array");
        // Non-vacuous: the per-tool loop below must cover all twenty-one tools.
        assert_eq!(tools.len(), 21);
        for tool in tools {
            let name = tool.get("name").and_then(Value::as_str).expect("tool name");
            let ann = tool
                .get("annotations")
                .unwrap_or_else(|| panic!("{name} advertises no annotations"));
            for hint in [
                "readOnlyHint",
                "destructiveHint",
                "idempotentHint",
                "openWorldHint",
            ] {
                assert!(
                    ann.get(hint).and_then(Value::as_bool).is_some(),
                    "{name} missing explicit boolean {hint}"
                );
            }
            let editing = matches!(
                name,
                "merge_pdfs"
                    | "split_pdf"
                    | "rotate_pdf_pages"
                    | "encrypt_pdf"
                    | "decrypt_pdf"
                    | "stamp_pdf"
                    | "add_pdf_watermark"
                    | "fill_pdf_form"
                    | "replace_pdf_text"
                    | "redraw_pdf_page"
            );
            assert_eq!(ann["readOnlyHint"], !editing, "{name} readOnlyHint");
            assert_eq!(ann["destructiveHint"], editing, "{name} destructiveHint");
            let idempotent = !matches!(name, "encrypt_pdf" | "redraw_pdf_page");
            assert_eq!(ann["idempotentHint"], idempotent, "{name} idempotentHint");
            // parse_pdf and redraw_pdf_page alone can dial out
            // (caller-supplied vlm_url / env).
            assert_eq!(
                ann["openWorldHint"],
                matches!(name, "parse_pdf" | "redraw_pdf_page"),
                "{name}"
            );
        }
    }

    #[test]
    fn page_range_arg_accepts_integer_and_string_only() {
        let cases: Vec<(Value, Option<&str>)> = vec![
            (json!({}), None),
            (json!({"page": null}), None),
            (json!({"page": 2}), Some("2")),
            (json!({"page": "2"}), Some("2")),
            (json!({"page": "1-3,7"}), Some("1-3,7")),
        ];
        for (args, expected) in cases {
            assert_eq!(
                arg_page_range(&args, "page").expect("page range"),
                expected.map(str::to_string),
                "args: {args}"
            );
        }
        // The `pages` alias resolves when `page` is absent.
        assert_eq!(
            arg_page_range_from(&json!({"pages": 3}), &["page", "pages"]).expect("alias"),
            Some("3".to_string())
        );
        for bad in [
            json!({"page": {}}),
            json!({"page": []}),
            json!({"page": true}),
            json!({"page": 2.5}),
        ] {
            let err = arg_page_range(&bad, "page").expect_err("wrong-typed page must error");
            assert!(err.contains("page"), "{err}");
        }
    }

    #[test]
    fn page_number_arg_accepts_integer_and_integer_string_only() {
        assert_eq!(arg_page_number(&json!({}), "page", 1).expect("default"), 1);
        assert_eq!(
            arg_page_number(&json!({"page": 2}), "page", 1).expect("integer"),
            2
        );
        assert_eq!(
            arg_page_number(&json!({"page": "2"}), "page", 1).expect("string"),
            2
        );
        for bad in [
            json!({"page": {}}),
            json!({"page": []}),
            json!({"page": 1.5}),
            json!({"page": "two"}),
        ] {
            assert!(arg_page_number(&bad, "page", 1).is_err(), "{bad}");
        }
    }

    #[tokio::test]
    async fn parse_pdf_roundtrip() {
        let path = fixture_file(
            "parse",
            razorpdf_core::test_fixtures::single_col_clean_pdf(),
        );
        let out = call_tool("parse_pdf", json!({"path": path})).await;
        assert!(!is_error(&out));
        assert!(result_text(&out).contains("RazorPDF Benchmark Document"));
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn inspect_layout_reports_pages() {
        let path = fixture_file(
            "inspect",
            razorpdf_core::test_fixtures::single_col_clean_pdf(),
        );
        let out = call_tool("inspect_pdf_layout", json!({"path": path})).await;
        let parsed: Value = serde_json::from_str(result_text(&out)).expect("json");
        assert_eq!(parsed["pages"][0]["spans"].as_u64().unwrap(), 17);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn extract_tables_finds_grid() {
        let path = fixture_file("tables", razorpdf_core::test_fixtures::bordered_table_pdf());
        let out = call_tool("extract_pdf_tables", json!({"path": path})).await;
        let parsed: Value = serde_json::from_str(result_text(&out)).expect("json");
        assert!(!parsed["tables"].as_array().expect("array").is_empty());
        assert!(parsed["tables"][0].get("rows").is_some());
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn toc_lists_headings_and_scores() {
        let path = fixture_file("toc", razorpdf_core::test_fixtures::single_col_clean_pdf());
        let out = call_tool("get_pdf_toc", json!({"path": path})).await;
        assert!(!is_error(&out), "{}", result_text(&out));
        let parsed: Value = serde_json::from_str(result_text(&out)).expect("json");
        assert_eq!(parsed["total_pages"], 1);
        assert!(parsed["toc"][0]["title"]
            .as_str()
            .unwrap()
            .contains("RazorPDF Benchmark"));
        assert_eq!(parsed["toc"][0]["level"], 1);
        assert_eq!(parsed["toc"][0]["page"], 1);
        assert!(!parsed["toc"][0]["chunk_id"].as_str().unwrap().is_empty());
        assert_eq!(parsed["page_scores"].as_array().expect("scores").len(), 1);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn search_finds_term_with_bbox() {
        let path = fixture_file(
            "search",
            razorpdf_core::test_fixtures::single_col_clean_pdf(),
        );
        let out = call_tool(
            "search_pdf_chunks",
            json!({"path": path, "query": "Benchmark", "top_k": 3}),
        )
        .await;
        assert!(!is_error(&out), "{}", result_text(&out));
        let parsed: Value = serde_json::from_str(result_text(&out)).expect("json");
        let hits = parsed["hits"].as_array().expect("hits");
        assert!(!hits.is_empty());
        assert!(hits[0]["markdown"].as_str().unwrap().contains("Benchmark"));
        assert!(hits[0].get("bbox").is_some());
        assert_eq!(hits[0]["page"], 1);
        assert!(hits.len() <= 3);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn page_range_slices_single_page() {
        let path = fixture_file("range", razorpdf_core::test_fixtures::split_paragraph_pdf());
        let out = call_tool(
            "read_pdf_page_range",
            json!({"path": path, "start_page": 1, "end_page": 1}),
        )
        .await;
        assert!(!is_error(&out), "{}", result_text(&out));
        let parsed: Value = serde_json::from_str(result_text(&out)).expect("json");
        assert_eq!(parsed["total_pages"], 2);
        for chunk in parsed["chunks"].as_array().expect("chunks") {
            assert_eq!(chunk["page_index"], 0);
        }
        assert!(!parsed["markdown"].as_str().unwrap().is_empty());
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn render_region_returns_webp_image() {
        let path = fixture_file("render", razorpdf_core::test_fixtures::bordered_table_pdf());
        let out = call_tool(
            "render_pdf_region",
            json!({"path": path, "page": 1, "bbox": [0.0, 0.0, 612.0, 792.0], "highlight": true}),
        )
        .await;
        let block = out
            .get("result")
            .and_then(|r| r.get("content"))
            .and_then(|c| c.get(0))
            .expect("content");
        assert_eq!(block["type"], "image");
        assert_eq!(block["mimeType"], "image/webp");
        assert!(block["data"].as_str().unwrap().starts_with("UklGR")); // base64 RIFF
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn unknown_tool_errors() {
        let out = call_tool("nope", json!({})).await;
        assert_eq!(out["error"]["code"], -32602);
    }

    #[tokio::test]
    async fn missing_path_is_error() {
        let out = call_tool("parse_pdf", json!({})).await;
        assert!(is_error(&out));
    }

    #[tokio::test]
    async fn blank_query_is_error() {
        let path = fixture_file("q", razorpdf_core::test_fixtures::single_col_clean_pdf());
        let out = call_tool("search_pdf_chunks", json!({"path": path, "query": "  "})).await;
        assert!(is_error(&out));
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn schema_tool_returns_structured_result() {
        let path = fixture_file(
            "schema",
            razorpdf_core::test_fixtures::single_col_clean_pdf(),
        );
        let schema = json!({
            "type": "object",
            "properties": {"title": {"type": "string", "title": "Document Title"}}
        });
        let out = call_tool(
            "extract_pdf_schema",
            json!({"path": path, "schema": schema}),
        )
        .await;
        assert!(!is_error(&out), "{}", result_text(&out));
        let parsed: Value = serde_json::from_str(result_text(&out)).expect("json");
        assert!(parsed.get("data").is_some());
        assert!(parsed.get("provenance").is_some());
        assert!(parsed.get("overall_confidence").is_some());
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn schema_tool_requires_schema_arg() {
        let path = fixture_file(
            "schema-err",
            razorpdf_core::test_fixtures::single_col_clean_pdf(),
        );
        let out = call_tool("extract_pdf_schema", json!({"path": path})).await;
        assert!(is_error(&out));
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn diff_tool_compares_revisions() {
        let old = fixture_file(
            "diff-old",
            razorpdf_core::test_fixtures::single_col_clean_pdf(),
        );
        let new = fixture_file(
            "diff-new",
            razorpdf_core::test_fixtures::single_col_clean_pdf(),
        );
        let out = call_tool("diff_pdfs", json!({"old_path": old, "new_path": new})).await;
        assert!(!is_error(&out), "{}", result_text(&out));
        let parsed: Value = serde_json::from_str(result_text(&out)).expect("json");
        assert!(parsed["unchanged"].as_u64().unwrap() > 0);
        assert_eq!(parsed["modified"], 0);
        assert_eq!(parsed["added"], 0);
        assert_eq!(parsed["removed"], 0);
        assert!(parsed.get("markdown_diff").is_some());
        let _ = std::fs::remove_file(parsed["old_path"].as_str().unwrap());
        let _ = std::fs::remove_file(parsed["new_path"].as_str().unwrap());
    }

    #[tokio::test]
    async fn annotations_tool_lists_links_forms_footnotes() {
        let path = fixture_file(
            "annots",
            razorpdf_core::test_fixtures::single_col_clean_pdf(),
        );
        let out = call_tool("extract_pdf_annotations_and_forms", json!({"path": path})).await;
        assert!(!is_error(&out), "{}", result_text(&out));
        let parsed: Value = serde_json::from_str(result_text(&out)).expect("json");
        assert!(parsed.get("links").is_some());
        assert!(parsed.get("form_fields").is_some());
        assert!(parsed.get("footnotes").is_some());
        let _ = std::fs::remove_file(&path);
    }
    #[tokio::test]
    async fn merge_split_rotate_tools_roundtrip() {
        let a = fixture_file(
            "edit-a",
            razorpdf_core::test_fixtures::single_col_clean_pdf(),
        );
        let b = fixture_file(
            "edit-b",
            razorpdf_core::test_fixtures::split_paragraph_pdf(),
        );
        let merged = fixture_file("edit-merged", Vec::new());
        let out = call_tool(
            "merge_pdfs",
            json!({"paths": [a.clone(), b.clone()], "output": merged, "bookmarks": true}),
        )
        .await;
        assert!(!is_error(&out), "{}", result_text(&out));
        let parsed: Value = serde_json::from_str(result_text(&out)).expect("json");
        assert_eq!(parsed["page_count"], 3);
        assert_eq!(parsed["input_page_counts"], json!([1, 2]));

        let split_out = fixture_file("edit-split", Vec::new());
        let out = call_tool(
            "split_pdf",
            json!({"path": merged.clone(), "ranges": "3", "output": split_out}),
        )
        .await;
        assert!(!is_error(&out), "{}", result_text(&out));
        let parsed: Value = serde_json::from_str(result_text(&out)).expect("json");
        assert_eq!(parsed["page_count"], 1);
        assert_eq!(parsed["pages"], json!([3]));

        let bad = call_tool(
            "split_pdf",
            json!({"path": merged.clone(), "ranges": "9", "output": split_out.clone()}),
        )
        .await;
        assert!(is_error(&bad));
        assert!(result_text(&bad).contains('9'), "{}", result_text(&bad));

        let rotated = fixture_file("edit-rotated", Vec::new());
        let out = call_tool(
            "rotate_pdf_pages",
            json!({"path": merged.clone(), "output": rotated, "degrees": 90}),
        )
        .await;
        assert!(!is_error(&out), "{}", result_text(&out));
        let bad = call_tool(
            "rotate_pdf_pages",
            json!({"path": merged.clone(), "output": rotated.clone(), "degrees": 45}),
        )
        .await;
        assert!(is_error(&bad));

        for p in [&a, &b, &merged, &split_out, &rotated] {
            let _ = std::fs::remove_file(p);
        }
    }

    #[tokio::test]
    async fn encrypt_decrypt_tools_roundtrip_without_echoing_password() {
        let src = fixture_file(
            "enc-src",
            razorpdf_core::test_fixtures::single_col_clean_pdf(),
        );
        let enc = fixture_file("enc-tool", Vec::new());
        let out = call_tool(
            "encrypt_pdf",
            json!({"path": src.clone(), "output": enc, "user_password": "tool-user-secret", "owner_password": "tool-owner-secret"}),
        )
        .await;
        assert!(!is_error(&out), "{}", result_text(&out));
        assert!(!result_text(&out).contains("tool-user-secret"));
        assert!(!result_text(&out).contains("tool-owner-secret"));

        let dec = fixture_file("dec-tool", Vec::new());
        let wrong = call_tool(
            "decrypt_pdf",
            json!({"path": enc.clone(), "output": dec.clone(), "password": "nope-secret"}),
        )
        .await;
        assert!(is_error(&wrong));
        assert!(!result_text(&wrong).contains("nope-secret"));

        let out = call_tool(
            "decrypt_pdf",
            json!({"path": enc.clone(), "output": dec, "password": "tool-user-secret"}),
        )
        .await;
        assert!(!is_error(&out), "{}", result_text(&out));
        assert!(!result_text(&out).contains("tool-user-secret"));

        for p in [&src, &enc, &dec] {
            let _ = std::fs::remove_file(p);
        }
    }

    #[tokio::test]
    async fn replace_and_redraw_tools_roundtrip_and_gate() {
        let src = fixture_file("p3-src", razorpdf_core::test_fixtures::draft_status_pdf());
        let out_path = fixture_file("p3-replaced", Vec::new());
        let out = call_tool(
            "replace_pdf_text",
            json!({"path": src.clone(), "output": out_path.clone(), "rules": ["DRAFT=>FINAL"]}),
        )
        .await;
        assert!(!is_error(&out), "{}", result_text(&out));
        let parsed: Value = serde_json::from_str(result_text(&out)).expect("json");
        assert_eq!(parsed["replaced"].as_array().expect("replaced").len(), 1);
        let bytes = std::fs::read(&out_path).expect("read replaced");
        let pages = extractor::extract_document(&bytes, &out_path).expect("extract");
        let text = pages
            .iter()
            .flat_map(|p| p.spans.iter().map(|s| s.text.as_str()))
            .collect::<Vec<_>>()
            .join(" ");
        assert!(text.contains("FINAL"), "{text}");
        assert!(!text.contains("DRAFT"), "{text}");

        // Redraw capability gate: no image_response -> typed tool error,
        // and no network call is attempted.
        let redraw_out = fixture_file("p3-redrawn", Vec::new());
        let gated = call_tool(
            "redraw_pdf_page",
            json!({"path": src.clone(), "output": redraw_out.clone(), "page": 1, "instruction": "make it blue", "vlm_url": "http://127.0.0.1:9/unused"}),
        )
        .await;
        assert!(is_error(&gated));
        assert!(
            result_text(&gated).contains("image_response"),
            "{}",
            result_text(&gated)
        );

        // Malformed rule string names the rule.
        let bad = call_tool(
            "replace_pdf_text",
            json!({"path": src.clone(), "output": out_path.clone(), "rules": ["NOSEP"]}),
        )
        .await;
        assert!(is_error(&bad));
        assert!(result_text(&bad).contains("NOSEP"), "{}", result_text(&bad));

        for p in [&src, &out_path, &redraw_out] {
            let _ = std::fs::remove_file(p);
        }
    }
}
