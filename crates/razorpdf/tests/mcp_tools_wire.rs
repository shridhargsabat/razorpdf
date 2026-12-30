//! Wire-level MCP tests: every tool driven over real stdio JSON-RPC.
//! Expected values mirror the in-process unit tests in `mcp_server.rs`.

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

/// Live MCP child with line-oriented JSON-RPC; kills the child on drop.
struct McpClient {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl McpClient {
    fn spawn() -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_razorpdf"))
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn razorpdf mcp");
        let stdin = child.stdin.take().expect("stdin");
        let stdout = BufReader::new(child.stdout.take().expect("stdout"));
        Self {
            child,
            stdin,
            stdout,
            next_id: 1,
        }
    }

    fn request(&mut self, method: &str, params: serde_json::Value) -> serde_json::Value {
        let id = self.next_id;
        self.next_id += 1;
        let line = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        self.stdin
            .write_all(format!("{line}\n").as_bytes())
            .expect("write request");
        self.stdin.flush().expect("flush");
        let mut out = String::new();
        self.stdout.read_line(&mut out).expect("read response");
        let response: serde_json::Value = serde_json::from_str(&out).expect("response is JSON");
        assert_eq!(response["jsonrpc"], "2.0");
        assert_eq!(response["id"], id);
        response
    }

    fn notify(&mut self, method: &str) {
        let line = serde_json::json!({"jsonrpc": "2.0", "method": method});
        self.stdin
            .write_all(format!("{line}\n").as_bytes())
            .expect("write notification");
        self.stdin.flush().expect("flush");
    }

    fn call_tool(&mut self, name: &str, arguments: serde_json::Value) -> serde_json::Value {
        self.request(
            "tools/call",
            serde_json::json!({"name": name, "arguments": arguments}),
        )
    }
}

impl Drop for McpClient {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Write `bytes` to a uniquely-tagged temp PDF; returns its path.
/// Tags must be unique per test (tests run in parallel).
fn fixture_pdf(tag: &str, bytes: Vec<u8>) -> String {
    let dir = std::env::temp_dir().join("razorpdf-mcp-wire");
    std::fs::create_dir_all(&dir).expect("temp dir");
    let path = dir.join(format!("{tag}.pdf"));
    std::fs::write(&path, bytes).expect("write fixture");
    path.to_string_lossy().into_owned()
}

/// Tool-result text payload (MCP `content[0].text`).
fn tool_text(response: &serde_json::Value) -> &str {
    assert!(
        response.get("error").is_none(),
        "unexpected protocol error: {response}"
    );
    response["result"]["content"][0]["text"]
        .as_str()
        .expect("text content")
}

/// First content block (for non-text results like images).
fn first_block(response: &serde_json::Value) -> &serde_json::Value {
    assert!(
        response.get("error").is_none(),
        "unexpected protocol error: {response}"
    );
    &response["result"]["content"][0]
}

/// MCP `isError` tool-results flag (distinct from JSON-RPC `error`).
fn is_tool_error(response: &serde_json::Value) -> bool {
    response["result"]["isError"].as_bool().unwrap_or(false)
}

#[test]
fn wire_toc_lists_headings_and_scores() {
    let path = fixture_pdf(
        "wire-toc",
        razorpdf_core::test_fixtures::single_col_clean_pdf(),
    );
    let mut mcp = McpClient::spawn();
    let out = mcp.call_tool("get_pdf_toc", serde_json::json!({"path": path}));
    assert!(!is_tool_error(&out), "{}", tool_text(&out));
    let parsed: serde_json::Value = serde_json::from_str(tool_text(&out)).expect("json");
    assert_eq!(parsed["total_pages"], 1);
    assert!(parsed["toc"][0]["title"]
        .as_str()
        .unwrap()
        .contains("RazorPDF Benchmark"));
    assert_eq!(parsed["toc"][0]["level"], 1);
    assert_eq!(parsed["toc"][0]["page"], 1);
    assert!(!parsed["toc"][0]["chunk_id"].as_str().unwrap().is_empty());
    assert_eq!(parsed["page_scores"].as_array().expect("scores").len(), 1);
}

#[test]
fn wire_search_finds_term_with_bbox() {
    let path = fixture_pdf(
        "wire-search",
        razorpdf_core::test_fixtures::single_col_clean_pdf(),
    );
    let mut mcp = McpClient::spawn();
    let out = mcp.call_tool(
        "search_pdf_chunks",
        serde_json::json!({"path": path, "query": "Benchmark", "top_k": 3}),
    );
    assert!(!is_tool_error(&out), "{}", tool_text(&out));
    let parsed: serde_json::Value = serde_json::from_str(tool_text(&out)).expect("json");
    let hits = parsed["hits"].as_array().expect("hits");
    assert!(!hits.is_empty());
    assert!(hits[0]["markdown"].as_str().unwrap().contains("Benchmark"));
    assert!(hits[0].get("bbox").is_some());
    assert_eq!(hits[0]["page"], 1);
    assert!(hits.len() <= 3);

    // Blank queries are tool errors, not crashes or empty successes.
    let blank = mcp.call_tool(
        "search_pdf_chunks",
        serde_json::json!({"path": path, "query": "  "}),
    );
    assert!(is_tool_error(&blank));
}

#[test]
fn wire_page_range_slices_first_page() {
    let path = fixture_pdf(
        "wire-range",
        razorpdf_core::test_fixtures::split_paragraph_pdf(),
    );
    let mut mcp = McpClient::spawn();
    let out = mcp.call_tool(
        "read_pdf_page_range",
        serde_json::json!({"path": path, "start_page": 1, "end_page": 1}),
    );
    assert!(!is_tool_error(&out), "{}", tool_text(&out));
    let parsed: serde_json::Value = serde_json::from_str(tool_text(&out)).expect("json");
    assert_eq!(parsed["total_pages"], 2);
    let chunks = parsed["chunks"].as_array().expect("chunks");
    assert!(!chunks.is_empty());
    for chunk in chunks {
        assert_eq!(chunk["page_index"], 0);
    }
    assert!(!parsed["markdown"].as_str().unwrap().is_empty());
}

#[test]
fn wire_render_region_returns_webp_image() {
    let path = fixture_pdf(
        "wire-render",
        razorpdf_core::test_fixtures::bordered_table_pdf(),
    );
    let mut mcp = McpClient::spawn();
    let out = mcp.call_tool(
        "render_pdf_region",
        serde_json::json!({"path": path, "page": 1, "bbox": [0.0, 0.0, 612.0, 792.0], "highlight": true}),
    );
    let block = first_block(&out);
    assert_eq!(block["type"], "image");
    assert_eq!(block["mimeType"], "image/webp");
    assert!(block["data"].as_str().unwrap().starts_with("UklGR")); // base64 RIFF
}

#[test]
fn wire_schema_extraction_returns_data_and_provenance() {
    let path = fixture_pdf(
        "wire-schema",
        razorpdf_core::test_fixtures::single_col_clean_pdf(),
    );
    let schema = serde_json::json!({
        "type": "object",
        "properties": {"title": {"type": "string", "title": "Document Title"}}
    });
    let mut mcp = McpClient::spawn();
    let out = mcp.call_tool(
        "extract_pdf_schema",
        serde_json::json!({"path": path, "schema": schema}),
    );
    assert!(!is_tool_error(&out), "{}", tool_text(&out));
    let parsed: serde_json::Value = serde_json::from_str(tool_text(&out)).expect("json");
    assert!(parsed.get("data").is_some());
    assert!(parsed.get("provenance").is_some());
    assert!(parsed.get("overall_confidence").is_some());

    // Missing `schema` arg is a tool error, not a crash.
    let missing = mcp.call_tool("extract_pdf_schema", serde_json::json!({"path": path}));
    assert!(is_tool_error(&missing));
}

#[test]
fn wire_diff_identical_pdfs_all_unchanged() {
    let old = fixture_pdf(
        "wire-diff-old",
        razorpdf_core::test_fixtures::single_col_clean_pdf(),
    );
    let new = fixture_pdf(
        "wire-diff-new",
        razorpdf_core::test_fixtures::single_col_clean_pdf(),
    );
    let mut mcp = McpClient::spawn();
    let out = mcp.call_tool(
        "diff_pdfs",
        serde_json::json!({"old_path": old, "new_path": new}),
    );
    assert!(!is_tool_error(&out), "{}", tool_text(&out));
    let parsed: serde_json::Value = serde_json::from_str(tool_text(&out)).expect("json");
    assert!(parsed["unchanged"].as_u64().unwrap() > 0);
    assert_eq!(parsed["modified"], 0);
    assert_eq!(parsed["added"], 0);
    assert_eq!(parsed["removed"], 0);
    assert!(parsed.get("markdown_diff").is_some());
    assert_eq!(parsed["old_path"], old);
    assert_eq!(parsed["new_path"], new);
}

#[test]
fn wire_annotations_lists_links_forms_footnotes() {
    let path = fixture_pdf(
        "wire-annots",
        razorpdf_core::test_fixtures::single_col_clean_pdf(),
    );
    let mut mcp = McpClient::spawn();
    let out = mcp.call_tool(
        "extract_pdf_annotations_and_forms",
        serde_json::json!({"path": path}),
    );
    assert!(!is_tool_error(&out), "{}", tool_text(&out));
    let parsed: serde_json::Value = serde_json::from_str(tool_text(&out)).expect("json");
    assert!(parsed.get("links").is_some());
    assert!(parsed.get("form_fields").is_some());
    assert!(parsed.get("footnotes").is_some());
}

#[test]
fn wire_tools_list_carries_complete_annotations() {
    let mut mcp = McpClient::spawn();
    let listed = mcp.request("tools/list", serde_json::json!({}));
    let tools = listed["result"]["tools"].as_array().expect("tools array");
    // Non-vacuous: the loop below must cover all twenty-one tools.
    assert_eq!(tools.len(), 21);
    for tool in tools {
        let name = tool["name"].as_str().expect("tool name");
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
                ann.get(hint).and_then(serde_json::Value::as_bool).is_some(),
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
        assert_eq!(
            ann["openWorldHint"],
            matches!(name, "parse_pdf" | "redraw_pdf_page"),
            "{name}"
        );
    }
}

#[test]
fn wire_ping_and_notification_keep_session_alive() {
    let mut mcp = McpClient::spawn();
    let pong = mcp.request("ping", serde_json::json!({}));
    assert_eq!(pong["result"], serde_json::json!({}));
    // Notifications get no reply; the next request must still work.
    mcp.notify("notifications/initialized");
    let listed = mcp.request("tools/list", serde_json::json!({}));
    assert_eq!(
        listed["result"]["tools"].as_array().expect("tools").len(),
        21
    );
}

#[test]
fn wire_parse_real_invoice_sample() {
    let invoice = format!("{}/../../samples/invoice.pdf", env!("CARGO_MANIFEST_DIR"));
    assert!(std::path::Path::new(&invoice).exists(), "missing {invoice}");
    let mut mcp = McpClient::spawn();
    let out = mcp.call_tool("parse_pdf", serde_json::json!({"path": invoice}));
    assert!(!is_tool_error(&out), "{}", tool_text(&out));
    let parsed: serde_json::Value = serde_json::from_str(tool_text(&out)).expect("json");
    assert_eq!(parsed["total_pages"], 1);
    assert_eq!(parsed["fast_path_pages"], 1);
    assert_eq!(parsed["chunks"].as_array().expect("chunks").len(), 6);
    assert!(parsed["markdown"].as_str().unwrap().contains("TAX INVOICE"));
}

/// Output path inside the wire-temp dir (created only if unique per test).
fn output_pdf(tag: &str) -> String {
    let dir = std::env::temp_dir().join("razorpdf-mcp-wire");
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir.join(format!("{tag}.pdf"))
        .to_string_lossy()
        .into_owned()
}

#[test]
fn wire_merge_split_rotate_over_stdio() {
    let a = fixture_pdf(
        "wire-edit-a",
        razorpdf_core::test_fixtures::single_col_clean_pdf(),
    );
    let b = fixture_pdf(
        "wire-edit-b",
        razorpdf_core::test_fixtures::split_paragraph_pdf(),
    );
    let merged = output_pdf("wire-edit-merged");
    let mut mcp = McpClient::spawn();
    let out = mcp.call_tool(
        "merge_pdfs",
        serde_json::json!({"paths": [a, b], "output": merged, "bookmarks": true}),
    );
    assert!(!is_tool_error(&out), "{}", tool_text(&out));
    let parsed: serde_json::Value = serde_json::from_str(tool_text(&out)).expect("json");
    assert_eq!(parsed["page_count"], 3);
    assert_eq!(parsed["input_page_counts"], serde_json::json!([1, 2]));
    assert!(std::path::Path::new(&merged).exists());

    let split_out = output_pdf("wire-edit-split");
    let out = mcp.call_tool(
        "split_pdf",
        serde_json::json!({"path": merged, "ranges": "2", "output": split_out}),
    );
    assert!(!is_tool_error(&out), "{}", tool_text(&out));
    let parsed: serde_json::Value = serde_json::from_str(tool_text(&out)).expect("json");
    assert_eq!(parsed["page_count"], 1);
    assert_eq!(parsed["pages"], serde_json::json!([2]));

    // Out-of-range split is a tool error naming the token, not a crash.
    let bad = mcp.call_tool(
        "split_pdf",
        serde_json::json!({"path": merged.clone(), "ranges": "9", "output": split_out.clone()}),
    );
    assert!(is_tool_error(&bad));
    assert!(tool_text(&bad).contains('9'), "{}", tool_text(&bad));

    let rotated = output_pdf("wire-edit-rotated");
    let out = mcp.call_tool(
        "rotate_pdf_pages",
        serde_json::json!({"path": merged.clone(), "output": rotated, "degrees": 270, "pages": "1"}),
    );
    assert!(!is_tool_error(&out), "{}", tool_text(&out));
    let parsed: serde_json::Value = serde_json::from_str(tool_text(&out)).expect("json");
    assert_eq!(parsed["degrees"], 270);
    assert_eq!(parsed["pages"], serde_json::json!([1]));

    let bad = mcp.call_tool(
        "rotate_pdf_pages",
        serde_json::json!({"path": merged, "output": rotated, "degrees": 45}),
    );
    assert!(is_tool_error(&bad));
}

#[test]
fn wire_encrypt_decrypt_over_stdio_without_password_echo() {
    let src = fixture_pdf(
        "wire-enc-src",
        razorpdf_core::test_fixtures::single_col_clean_pdf(),
    );
    let enc = output_pdf("wire-enc-out");
    let mut mcp = McpClient::spawn();
    let out = mcp.call_tool(
        "encrypt_pdf",
        serde_json::json!({"path": src, "output": enc, "user_password": "wire-user-secret"}),
    );
    assert!(!is_tool_error(&out), "{}", tool_text(&out));
    assert!(!tool_text(&out).contains("wire-user-secret"));

    let dec = output_pdf("wire-dec-out");
    let wrong = mcp.call_tool(
        "decrypt_pdf",
        serde_json::json!({"path": enc.clone(), "output": dec.clone(), "password": "wire-wrong-secret"}),
    );
    assert!(is_tool_error(&wrong));
    assert!(!tool_text(&wrong).contains("wire-wrong-secret"));

    let out = mcp.call_tool(
        "decrypt_pdf",
        serde_json::json!({"path": enc, "output": dec, "password": "wire-user-secret"}),
    );
    assert!(!is_tool_error(&out), "{}", tool_text(&out));
    assert!(!tool_text(&out).contains("wire-user-secret"));
}

#[test]
fn wire_stamp_watermark_and_form_tools_over_stdio() {
    let src = fixture_pdf(
        "wire-p2-src",
        razorpdf_core::test_fixtures::split_paragraph_pdf(),
    );
    let stamp_src = fixture_pdf(
        "wire-p2-stamp-src",
        razorpdf_core::test_fixtures::single_col_clean_pdf(),
    );
    let form_src = fixture_pdf(
        "wire-p2-form",
        razorpdf_core::test_fixtures::annotated_form_pdf(),
    );
    let mut mcp = McpClient::spawn();

    // Text stamp on page 2 only; output exists and re-parses.
    let stamped = output_pdf("wire-p2-stamped");
    let out = mcp.call_tool(
        "stamp_pdf",
        serde_json::json!({
            "path": src.clone(), "output": stamped.clone(), "text": "WIREDSTAMP", "page": "2",
            "x": 72.0, "y": 700.0, "font_size": 18.0, "opacity": 0.9,
            "color": [1.0, 0.0, 0.0], "font": "Helvetica-Bold"
        }),
    );
    assert!(!is_tool_error(&out), "{}", tool_text(&out));
    let parsed: serde_json::Value = serde_json::from_str(tool_text(&out)).expect("json");
    assert_eq!(parsed["page_count"], 2);
    assert_eq!(parsed["pages"], serde_json::json!([2]));
    assert!(std::path::Path::new(&stamped).exists());
    let reparsed = mcp.call_tool("parse_pdf", serde_json::json!({"path": stamped}));
    assert!(!is_tool_error(&reparsed), "{}", tool_text(&reparsed));
    let parsed: serde_json::Value = serde_json::from_str(tool_text(&reparsed)).expect("json");
    assert_eq!(parsed["total_pages"], 2);

    // Both text and image is a tool error naming the choice.
    let both = mcp.call_tool(
        "stamp_pdf",
        serde_json::json!({"path": src, "output": output_pdf("wire-p2-both"), "text": "x", "image": "/nonexistent.png"}),
    );
    assert!(is_tool_error(&both));
    assert!(
        tool_text(&both).contains("exactly one"),
        "{}",
        tool_text(&both)
    );

    // Watermark: page count preserved, output re-parses.
    let wm = output_pdf("wire-p2-watermarked");
    let out = mcp.call_tool(
        "add_pdf_watermark",
        serde_json::json!({"path": src.clone(), "output": wm.clone(), "stamp_pdf": stamp_src, "under": true}),
    );
    assert!(!is_tool_error(&out), "{}", tool_text(&out));
    let parsed: serde_json::Value = serde_json::from_str(tool_text(&out)).expect("json");
    assert_eq!(parsed["page_count"], 2);
    assert!(std::path::Path::new(&wm).exists());
    let reparsed = mcp.call_tool("parse_pdf", serde_json::json!({"path": wm}));
    assert!(!is_tool_error(&reparsed), "{}", tool_text(&reparsed));

    // Form fields on the annotated-form fixture: FullName text field
    // prefilled with "Ada Lovelace".
    let listed = mcp.call_tool(
        "list_pdf_form_fields",
        serde_json::json!({"path": form_src}),
    );
    assert!(!is_tool_error(&listed), "{}", tool_text(&listed));
    let parsed: serde_json::Value = serde_json::from_str(tool_text(&listed)).expect("json");
    let fields = parsed["fields"].as_array().expect("fields array");
    assert!(!fields.is_empty(), "{parsed}");
    let fullname = fields
        .iter()
        .find(|f| f["name"] == "FullName")
        .unwrap_or_else(|| panic!("FullName missing: {parsed}"));
    assert_eq!(fullname["type"], "text");
    assert_eq!(fullname["value"], "Ada Lovelace");

    // Fill + list roundtrip, then flatten to zero fields.
    let filled = output_pdf("wire-p2-filled");
    let out = mcp.call_tool(
        "fill_pdf_form",
        serde_json::json!({"path": form_src.clone(), "output": filled.clone(), "values": {"FullName": "Grace Hopper", "Subscribe": true}}),
    );
    assert!(!is_tool_error(&out), "{}", tool_text(&out));
    assert!(std::path::Path::new(&filled).exists());
    let listed = mcp.call_tool("list_pdf_form_fields", serde_json::json!({"path": filled}));
    let parsed: serde_json::Value = serde_json::from_str(tool_text(&listed)).expect("json");
    let fields = parsed["fields"].as_array().expect("fields array");
    let fullname = fields
        .iter()
        .find(|f| f["name"] == "FullName")
        .unwrap_or_else(|| panic!("FullName missing after fill: {parsed}"));
    assert_eq!(fullname["value"], "Grace Hopper");

    let unknown = mcp.call_tool(
        "fill_pdf_form",
        serde_json::json!({"path": form_src.clone(), "output": output_pdf("wire-p2-unknown"), "values": {"NoSuchField": "x"}}),
    );
    assert!(is_tool_error(&unknown));
    assert!(
        tool_text(&unknown).contains("NoSuchField"),
        "{}",
        tool_text(&unknown)
    );
}

/// Minimal one-page PDF whose only field is a valued, visible text
/// widget with a degenerate zero-width `/Rect` — flatten cannot draw
/// it, so it is kept as a live field (D8 residual). Hand-assembled
/// with a computed xref table; mirrors the `one_widget_pdf` builders
/// in the `commands.rs` / `mcp_server.rs` unit tests.
fn stuck_field_pdf() -> Vec<u8> {
    fn stream_obj(dict: &str, body: &[u8]) -> Vec<u8> {
        let mut obj = format!("<< {dict} /Length {} >>\nstream\n", body.len()).into_bytes();
        obj.extend_from_slice(body);
        obj.extend_from_slice(b"\nendstream");
        obj
    }
    let objs: Vec<Vec<u8>> = vec![
        b"<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [5 0 R] >> >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R /Annots [5 0 R] /Resources << /Font << /F1 6 0 R >> >> >>".to_vec(),
        stream_obj("", b"BT /F1 11 Tf 72 700 Td (Stuck page) Tj ET"),
        b"<< /Type /Annot /Subtype /Widget /FT /Tx /T (StuckField) /V (KeepMe99) /Rect [72 620 72 640] /DA (/Helv 12 Tf 0 g) /AP << /N 7 0 R >> >>".to_vec(),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>".to_vec(),
        stream_obj(
            "/Type /XObject /Subtype /Form /BBox [0 0 200 20] /Resources << /Font << /F1 6 0 R >> >>",
            b"BT /F1 11 Tf 2 5 Td (KeepMe99) Tj ET",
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
    out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objs.len() + 1).as_bytes());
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
fn wire_fill_pdf_form_flatten_reports_unflattenable() {
    // D8 residual surface over real stdio: flatten keeps the
    // undrawable valued widget live and the MCP result must name it
    // in `unflattenable` (mirrors the in-process MCP unit test).
    let src = fixture_pdf("wire-unflattenable-src", stuck_field_pdf());
    let mut mcp = McpClient::spawn();
    // Non-vacuity: the fixture really carries the valued field.
    let listed = mcp.call_tool(
        "list_pdf_form_fields",
        serde_json::json!({"path": src.clone()}),
    );
    assert!(!is_tool_error(&listed), "{}", tool_text(&listed));
    let parsed: serde_json::Value = serde_json::from_str(tool_text(&listed)).expect("json");
    let fields = parsed["fields"].as_array().expect("fields array");
    assert_eq!(fields.len(), 1, "{parsed}");
    assert_eq!(fields[0]["name"], "StuckField", "{parsed}");
    assert_eq!(fields[0]["value"], "KeepMe99", "{parsed}");

    let filled = output_pdf("wire-unflattenable-filled");
    let out = mcp.call_tool(
        "fill_pdf_form",
        serde_json::json!({"path": src, "output": filled.clone(), "values": {"StuckField": "KeepMe99"}, "flatten": true}),
    );
    assert!(!is_tool_error(&out), "{}", tool_text(&out));
    let parsed: serde_json::Value = serde_json::from_str(tool_text(&out)).expect("json");
    assert_eq!(
        parsed["unflattenable"],
        serde_json::json!(["StuckField"]),
        "kept valued field must reach the MCP wire result: {parsed}"
    );
    assert_eq!(parsed["hidden_skipped"], serde_json::json!([]), "{parsed}");
    assert!(std::path::Path::new(&filled).exists());
    // The kept field survives as a live field with its value.
    let listed = mcp.call_tool("list_pdf_form_fields", serde_json::json!({"path": filled}));
    assert!(!is_tool_error(&listed), "{}", tool_text(&listed));
    let parsed: serde_json::Value = serde_json::from_str(tool_text(&listed)).expect("json");
    let fields = parsed["fields"].as_array().expect("fields array");
    assert_eq!(fields.len(), 1, "{parsed}");
    assert_eq!(fields[0]["name"], "StuckField", "{parsed}");
    assert_eq!(fields[0]["value"], "KeepMe99", "{parsed}");
}

#[test]
fn wire_stamp_pdf_multibyte_colour_errors_and_server_survives() {
    let src = fixture_pdf(
        "wire-p2-colour-src",
        razorpdf_core::test_fixtures::single_col_clean_pdf(),
    );
    let mut mcp = McpClient::spawn();
    // Multibyte #hex colour: must be a tool error, not a panic that kills
    // the stdio server (previously exit 101 with no JSON-RPC response).
    let bad = mcp.call_tool(
        "stamp_pdf",
        serde_json::json!({
            "path": src, "output": output_pdf("wire-p2-colour-out"), "text": "X",
            "color": "#ééé"
        }),
    );
    assert!(is_tool_error(&bad), "expected tool error, got {bad}");
    assert!(
        tool_text(&bad).contains("invalid colour"),
        "{}",
        tool_text(&bad)
    );
    // Server is still alive and answers the next request.
    let pong = mcp.request("ping", serde_json::json!({}));
    assert_eq!(pong["result"], serde_json::json!({}));
    let listed = mcp.request("tools/list", serde_json::json!({}));
    assert_eq!(
        listed["result"]["tools"].as_array().expect("tools").len(),
        21
    );
}

#[test]
fn wire_replace_pdf_text_reparses_without_draft() {
    let src = fixture_pdf(
        "wire-p3-draft",
        razorpdf_core::test_fixtures::draft_status_pdf(),
    );
    let out_path = fixture_pdf("wire-p3-final", Vec::new());
    let mut mcp = McpClient::spawn();
    let out = mcp.call_tool(
        "replace_pdf_text",
        serde_json::json!({"path": src, "output": out_path.clone(), "rules": ["DRAFT=>FINAL"]}),
    );
    assert!(!is_tool_error(&out), "{}", tool_text(&out));
    let parsed: serde_json::Value = serde_json::from_str(tool_text(&out)).expect("json");
    assert_eq!(
        parsed["replaced"].as_array().expect("replaced").len(),
        1,
        "{parsed}"
    );
    assert_eq!(parsed["replaced"][0]["page"], 1);
    assert!(std::path::Path::new(&out_path).exists());
    // Re-parse the output over the wire: FINAL present, DRAFT gone.
    let reparsed = mcp.call_tool("parse_pdf", serde_json::json!({"path": out_path}));
    assert!(!is_tool_error(&reparsed), "{}", tool_text(&reparsed));
    let text = tool_text(&reparsed);
    assert!(text.contains("FINAL"), "{text}");
    assert!(!text.contains("DRAFT"), "{text}");
    // Server survives a malformed rule.
    let bad = mcp.call_tool(
        "replace_pdf_text",
        serde_json::json!({"path": out_path.clone(), "output": out_path, "rules": ["NOSEP"]}),
    );
    assert!(is_tool_error(&bad));
    let pong = mcp.request("ping", serde_json::json!({}));
    assert_eq!(pong["result"], serde_json::json!({}));
}

/// One-shot loopback mock image-edit endpoint returning a WebP page
/// rendered from the draft fixture itself. Also returns the bodies of
/// every request it receives, so callers can pin the receive path
/// (the capability gate must dial nothing; a successful redraw must
/// dial exactly once) instead of inferring it from the tool result.
fn spawn_mock_redraw_endpoint() -> (u16, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    use base64::Engine as _;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    let pdf = razorpdf_core::test_fixtures::draft_status_pdf();
    let pages = razorpdf_core::extractor::extract_document(&pdf, "mock.pdf").expect("extract");
    let canvas = razorpdf_core::vlm::cropper::render_synthetic_canvas(&pages[0], 72);
    let webp = razorpdf_core::vlm::cropper::encode_webp(&canvas, 80).expect("encode webp");
    let b64 = base64::engine::general_purpose::STANDARD.encode(&webp);
    let payload = format!(
        "{{\"choices\":[{{\"message\":{{\"content\":\"![redrawn](data:image/webp;base64,{b64})\"}}}}]}}"
    );
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock");
    let port = listener.local_addr().expect("addr").port();
    let received = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let received_in_thread = std::sync::Arc::clone(&received);
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(15)))
            .expect("timeout");
        let mut reader = BufReader::new(stream.try_clone().expect("clone"));
        let mut content_len = 0usize;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).expect("header") == 0 || line == "\r\n" {
                break;
            }
            if let Some(len) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                content_len = len.trim().parse().unwrap_or(0);
            }
        }
        let mut body = vec![0u8; content_len];
        reader.read_exact(&mut body).expect("body");
        // Record BEFORE responding, so a client that has received the
        // response can rely on the request being visible here.
        if let Ok(mut seen) = received_in_thread.lock() {
            seen.push(String::from_utf8_lossy(&body).into_owned());
        }
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{payload}",
            payload.len()
        );
        let _ = stream.write_all(response.as_bytes());
        let _ = stream.flush();
    });
    (port, received)
}

#[test]
fn wire_redraw_pdf_page_against_mock_endpoint() {
    let src = fixture_pdf(
        "wire-p3-redraw-src",
        razorpdf_core::test_fixtures::draft_status_pdf(),
    );
    let (port, received) = spawn_mock_redraw_endpoint();
    let out_path = fixture_pdf("wire-p3-redrawn", Vec::new());
    let mut mcp = McpClient::spawn();
    // Capability gate first: no image_response -> tool error, no call.
    let gated = mcp.call_tool(
        "redraw_pdf_page",
        serde_json::json!({
            "path": src.clone(), "output": out_path.clone(), "page": 1,
            "instruction": "make it blue", "vlm_url": format!("http://127.0.0.1:{port}/chat/completions")
        }),
    );
    assert!(is_tool_error(&gated), "{gated}");
    assert!(
        tool_text(&gated).contains("image_response"),
        "{}",
        tool_text(&gated)
    );
    // The gate is synchronous: by the time its error returns, a dial
    // would already have been recorded. Pin that it dialled nothing —
    // the one-shot mock must still be waiting for the real call below.
    assert!(
        received.lock().expect("received lock").is_empty(),
        "capability gate must not dial the endpoint"
    );

    let out = mcp.call_tool(
        "redraw_pdf_page",
        serde_json::json!({
            "path": src, "output": out_path.clone(), "page": 1,
            "instruction": "make it blue",
            "vlm_url": format!("http://127.0.0.1:{port}/chat/completions"),
            "vlm_model": "mock-image-model",
            "image_response": true,
            "ocr": false
        }),
    );
    // Redraw requires a REAL raster (pdftoppm); there is no synthetic
    // fallback. With poppler present the redraw succeeds; without it
    // the tool must surface the typed raster error instead. Probe
    // like the tesseract test below so the suite stays green on
    // hosts without poppler — UNLESS RAZORPDF_REQUIRE_POPPLER is set
    // (both GitHub workflows set it to "1" and install poppler-utils):
    // then a missing pdftoppm FAILS the test instead of silently
    // exercising only the error branch, so CI can never regress to
    // zero success-path coverage unnoticed.
    let pdftoppm_present = std::process::Command::new("pdftoppm")
        .arg("-v")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    let poppler_required =
        std::env::var_os("RAZORPDF_REQUIRE_POPPLER").is_some_and(|v| !v.is_empty() && v != "0");
    if pdftoppm_present {
        assert!(!is_tool_error(&out), "{}", tool_text(&out));
        let parsed: serde_json::Value = serde_json::from_str(tool_text(&out)).expect("json");
        assert_eq!(parsed["page"], 1);
        assert_eq!(parsed["ocr"], "disabled");
        assert!(parsed["width_px"].as_u64().expect("width") > 0, "{parsed}");
        assert!(
            std::fs::metadata(&out_path).expect("output").len() > 0,
            "redrawn output must be non-empty"
        );
        // Success path, pinned non-vacuously: the mock endpoint must
        // have received exactly one image-edit request carrying the
        // configured model and a raster. A redraw that never dialled
        // (or dialled the wrong thing) cannot pass on the tool result
        // alone. CI installs poppler-utils (see ci.yml) and sets
        // RAZORPDF_REQUIRE_POPPLER=1, so this branch — not the error
        // branch — is what CI exercises.
        let seen = received.lock().expect("received lock");
        assert_eq!(seen.len(), 1, "mock endpoint requests: {seen:?}");
        assert!(
            seen[0].contains("mock-image-model"),
            "request must carry the configured model: {}",
            &seen[0][..seen[0].len().min(200)]
        );
        assert!(
            seen[0].contains("image_url"),
            "request must carry a page raster as image_url"
        );
    } else if poppler_required {
        panic!(
            "pdftoppm is missing but RAZORPDF_REQUIRE_POPPLER is set: \
             install poppler-utils (both GitHub workflows do) so the \
             redraw success path is exercised; tool output was: {}",
            tool_text(&out)
        );
    } else {
        assert!(is_tool_error(&out), "{out}");
        assert!(tool_text(&out).contains("pdftoppm"), "{}", tool_text(&out));
    }
    // Server stays alive after the network-dialling tool.
    let pong = mcp.request("ping", serde_json::json!({}));
    assert_eq!(pong["result"], serde_json::json!({}));
}

#[test]
fn wire_parse_pdf_ocr_tesseract_resolves_scanned_page() {
    let path = fixture_pdf(
        "wire-p4-scanned",
        razorpdf_core::test_fixtures::scanned_text_pdf(),
    );
    let mut mcp = McpClient::spawn();
    // Default (no ocr property): unchanged unresolved marker.
    let plain = mcp.call_tool("parse_pdf", serde_json::json!({"path": path.clone()}));
    assert!(!is_tool_error(&plain), "{}", tool_text(&plain));
    let parsed: serde_json::Value = serde_json::from_str(tool_text(&plain)).expect("json");
    let markdown = parsed["markdown"].as_str().expect("markdown");
    assert!(
        markdown.contains("<!-- empty unresolved VLM region -->"),
        "default parse changed: {markdown}"
    );

    // ocr=tesseract: with the binary present the drawn word resolves;
    // without it the report carries the explicit OCR-skipped reason.
    // Either way the tool succeeds and the server stays alive.
    let tesseract_present = std::process::Command::new("tesseract")
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    let out = mcp.call_tool(
        "parse_pdf",
        serde_json::json!({"path": path.clone(), "ocr": "tesseract"}),
    );
    assert!(!is_tool_error(&out), "{}", tool_text(&out));
    let parsed: serde_json::Value = serde_json::from_str(tool_text(&out)).expect("json");
    let markdown = parsed["markdown"].as_str().expect("markdown");
    if tesseract_present {
        assert!(
            markdown.to_uppercase().contains("RAZOR"),
            "expected OCR'd word, got: {markdown}"
        );
    } else {
        assert!(
            markdown.contains("<!-- OCR skipped:"),
            "missing tesseract must surface a skipped reason, got: {markdown}"
        );
    }
    assert!(!markdown.contains("empty unresolved"), "{markdown}");

    // ocr=tesseract also wins over a (bogus) vlm_url: no network dial.
    let both = mcp.call_tool(
        "parse_pdf",
        serde_json::json!({
            "path": path.clone(),
            "ocr": "tesseract",
            "vlm_url": "http://127.0.0.1:9/unreachable"
        }),
    );
    assert!(!is_tool_error(&both), "{}", tool_text(&both));

    // Invalid ocr value: tool error naming the value, server alive.
    let bad = mcp.call_tool(
        "parse_pdf",
        serde_json::json!({"path": path, "ocr": "tessearct"}),
    );
    assert!(is_tool_error(&bad), "{bad}");
    assert!(tool_text(&bad).contains("tessearct"), "{}", tool_text(&bad));
    let pong = mcp.request("ping", serde_json::json!({}));
    assert_eq!(pong["result"], serde_json::json!({}));
}

/// Minimal one-page PDF whose content stream carries an inline image
/// with NO colour space (`BI /W 1 /H 1 /BPC 8 ID x EI`). lopdf unwraps
/// the missing colour space while decoding, so extraction panics.
fn inline_image_without_colorspace_pdf() -> Vec<u8> {
    let content = b"q BI /W 1 /H 1 /BPC 8 ID x EI Q\n";
    let objects: Vec<Vec<u8>> = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R /Resources << >> >>"
            .to_vec(),
        format!(
            "<< /Length {} >>\nstream\n{}endstream",
            content.len(),
            String::from_utf8_lossy(content)
        )
        .into_bytes(),
    ];
    let mut pdf = b"%PDF-1.7\n".to_vec();
    let mut offsets = Vec::with_capacity(objects.len());
    for (i, body) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        pdf.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
        pdf.extend_from_slice(body);
        pdf.extend_from_slice(b"\nendobj\n");
    }
    let xref_at = pdf.len();
    pdf.extend_from_slice(format!("xref\n0 {}\n", objects.len() + 1).as_bytes());
    pdf.extend_from_slice(b"0000000000 65535 f \n");
    for offset in &offsets {
        pdf.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    pdf.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_at}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );
    pdf
}

#[test]
fn wire_crafted_inline_image_errors_and_server_survives() {
    let path = fixture_pdf("wire-crafted-bi", inline_image_without_colorspace_pdf());
    let mut mcp = McpClient::spawn();
    // The crafted page panics lopdf's inline-image decode; the tool must
    // return a normal error result instead of killing the server.
    let out = mcp.call_tool("parse_pdf", serde_json::json!({"path": path}));
    assert!(is_tool_error(&out), "expected tool error, got {out}");
    assert!(
        tool_text(&out).contains("panicked") || tool_text(&out).contains("inline"),
        "{}",
        tool_text(&out)
    );
    // Server is still alive and answers the next request.
    let listed = mcp.request("tools/list", serde_json::json!({}));
    assert_eq!(
        listed["result"]["tools"].as_array().expect("tools").len(),
        21
    );
    let pong = mcp.request("ping", serde_json::json!({}));
    assert_eq!(pong["result"], serde_json::json!({}));
}

#[test]
fn wire_numeric_page_args_scope_edits_and_bad_types_error() {
    let src = fixture_pdf(
        "wire-numeric-src",
        razorpdf_core::test_fixtures::split_paragraph_pdf(),
    );
    let mut mcp = McpClient::spawn();

    // Numeric `page: 2` on stamp must stamp ONLY page 2 (never all pages).
    let stamped = output_pdf("wire-numeric-stamped");
    let out = mcp.call_tool(
        "stamp_pdf",
        serde_json::json!({
            "path": src.clone(), "output": stamped, "text": "NUMERICSTAMP", "page": 2,
            "x": 72.0, "y": 700.0
        }),
    );
    assert!(!is_tool_error(&out), "{}", tool_text(&out));
    let parsed: serde_json::Value = serde_json::from_str(tool_text(&out)).expect("json");
    assert_eq!(parsed["pages"], serde_json::json!([2]), "{parsed}");
    assert_eq!(parsed["page_count"], 2);

    // Numeric `pages: 2` on rotate must rotate ONLY page 2.
    let rotated = output_pdf("wire-numeric-rotated");
    let out = mcp.call_tool(
        "rotate_pdf_pages",
        serde_json::json!({
            "path": src.clone(), "output": rotated, "degrees": 90, "pages": 2
        }),
    );
    assert!(!is_tool_error(&out), "{}", tool_text(&out));
    let parsed: serde_json::Value = serde_json::from_str(tool_text(&out)).expect("json");
    assert_eq!(parsed["pages"], serde_json::json!([2]), "{parsed}");

    // Replace on a two-page document where BOTH pages carry DRAFT:
    // numeric `page: 2` must replace only the page-2 occurrence.
    let draft = fixture_pdf(
        "wire-numeric-draft",
        razorpdf_core::test_fixtures::draft_status_pdf(),
    );
    let merged = output_pdf("wire-numeric-merged");
    let out = mcp.call_tool(
        "merge_pdfs",
        serde_json::json!({"paths": [draft.clone(), draft], "output": merged.clone()}),
    );
    assert!(!is_tool_error(&out), "{}", tool_text(&out));
    let replaced_out = output_pdf("wire-numeric-replaced");
    let out = mcp.call_tool(
        "replace_pdf_text",
        serde_json::json!({
            "path": merged, "output": replaced_out.clone(),
            "rules": ["DRAFT=>FINAL"], "page": 2
        }),
    );
    assert!(!is_tool_error(&out), "{}", tool_text(&out));
    let parsed: serde_json::Value = serde_json::from_str(tool_text(&out)).expect("json");
    let replaced = parsed["replaced"].as_array().expect("replaced");
    assert_eq!(replaced.len(), 1, "{parsed}");
    assert_eq!(replaced[0]["page"], 2, "{parsed}");

    // Wrong-typed page args are tool errors naming the argument, never a
    // silent "all pages" fallback.
    let bad_stamp = mcp.call_tool(
        "stamp_pdf",
        serde_json::json!({
            "path": src.clone(), "output": output_pdf("wire-numeric-badstamp"),
            "text": "X", "page": {}
        }),
    );
    assert!(is_tool_error(&bad_stamp), "{bad_stamp}");
    assert!(
        tool_text(&bad_stamp).contains("page"),
        "{}",
        tool_text(&bad_stamp)
    );

    let bad_rotate = mcp.call_tool(
        "rotate_pdf_pages",
        serde_json::json!({
            "path": src.clone(), "output": output_pdf("wire-numeric-badrotate"),
            "degrees": 90, "pages": {}
        }),
    );
    assert!(is_tool_error(&bad_rotate), "{bad_rotate}");
    assert!(
        tool_text(&bad_rotate).contains("pages"),
        "{}",
        tool_text(&bad_rotate)
    );

    let bad_replace = mcp.call_tool(
        "replace_pdf_text",
        serde_json::json!({
            "path": src.clone(), "output": output_pdf("wire-numeric-badreplace"),
            "rules": ["First=>Only"], "page": {}
        }),
    );
    assert!(is_tool_error(&bad_replace), "{bad_replace}");
    assert!(
        tool_text(&bad_replace).contains("page"),
        "{}",
        tool_text(&bad_replace)
    );

    // A numeric owner_password must error, not silently fall back to the
    // user password.
    let bad_enc = mcp.call_tool(
        "encrypt_pdf",
        serde_json::json!({
            "path": src.clone(), "output": output_pdf("wire-numeric-badenc"),
            "user_password": "wire-user-secret", "owner_password": 42
        }),
    );
    assert!(is_tool_error(&bad_enc), "{bad_enc}");
    assert!(
        tool_text(&bad_enc).contains("owner_password"),
        "{}",
        tool_text(&bad_enc)
    );
    assert!(!tool_text(&bad_enc).contains("wire-user-secret"));

    // Wrong-typed single-page args on the remaining page-taking tools
    // error instead of silently defaulting to page 1.
    let bad_render = mcp.call_tool(
        "render_pdf_region",
        serde_json::json!({
            "path": src.clone(), "page": {}, "bbox": [0.0, 0.0, 612.0, 792.0]
        }),
    );
    assert!(is_tool_error(&bad_render), "{bad_render}");
    assert!(
        tool_text(&bad_render).contains("page"),
        "{}",
        tool_text(&bad_render)
    );

    let bad_range = mcp.call_tool(
        "read_pdf_page_range",
        serde_json::json!({"path": src.clone(), "start_page": {}}),
    );
    assert!(is_tool_error(&bad_range), "{bad_range}");
    assert!(
        tool_text(&bad_range).contains("start_page"),
        "{}",
        tool_text(&bad_range)
    );

    // Server is still alive after all the bad-argument calls.
    let pong = mcp.request("ping", serde_json::json!({}));
    assert_eq!(pong["result"], serde_json::json!({}));
}

#[test]
fn wire_rotate_singular_page_key_rotates_only_that_page() {
    // N11: `{"page": 2}` must rotate ONLY page 2. Pre-fix `tool_rotate_pdf_pages`
    // read only `pages`, so the singular key was ignored and the report was
    // `pages: [1, 2]` (every page rotated) instead of `[2]`.
    let src = fixture_pdf(
        "wire-rotate-page-src",
        razorpdf_core::test_fixtures::split_paragraph_pdf(),
    );
    let rotated = output_pdf("wire-rotate-page-rotated");
    let mut mcp = McpClient::spawn();
    let out = mcp.call_tool(
        "rotate_pdf_pages",
        serde_json::json!({
            "path": src, "output": rotated, "degrees": 90, "page": 2
        }),
    );
    assert!(!is_tool_error(&out), "{}", tool_text(&out));
    let parsed: serde_json::Value = serde_json::from_str(tool_text(&out)).expect("json");
    assert_eq!(parsed["pages"], serde_json::json!([2]), "{parsed}");
    assert_eq!(parsed["page_count"], 2, "{parsed}");
    assert_eq!(parsed["degrees"], 90, "{parsed}");
}
