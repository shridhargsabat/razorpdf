//! CLI smoke tests for the editing subcommands, driven through the real
//! `razorpdf` binary via `CARGO_BIN_EXE_razorpdf`.

use std::process::Command;

/// Write a generated fixture PDF to a uniquely-tagged temp path.
fn fixture_pdf(tag: &str, bytes: Vec<u8>) -> String {
    let dir = std::env::temp_dir().join("razorpdf-cli-wire");
    std::fs::create_dir_all(&dir).expect("temp dir");
    let path = dir.join(format!("{tag}.pdf"));
    std::fs::write(&path, bytes).expect("write fixture");
    path.to_string_lossy().into_owned()
}

fn output_pdf(tag: &str) -> String {
    let dir = std::env::temp_dir().join("razorpdf-cli-wire");
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir.join(format!("{tag}.pdf"))
        .to_string_lossy()
        .into_owned()
}

/// Run the binary and parse its single-line JSON stdout report.
fn run_json(args: &[&str]) -> (bool, serde_json::Value, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_razorpdf"))
        .args(args)
        .output()
        .expect("run razorpdf");
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    let parsed = serde_json::from_str(stdout.trim()).unwrap_or(serde_json::Value::Null);
    (out.status.success(), parsed, stderr)
}

#[test]
fn cli_merge_then_split_roundtrip() {
    let a = fixture_pdf(
        "cli-merge-a",
        razorpdf_core::test_fixtures::single_col_clean_pdf(),
    );
    let b = fixture_pdf(
        "cli-merge-b",
        razorpdf_core::test_fixtures::split_paragraph_pdf(),
    );
    let merged = output_pdf("cli-merged");
    let (ok, report, stderr) = run_json(&["merge", &a, &b, "-o", &merged, "--bookmarks"]);
    assert!(ok, "merge failed: {stderr}");
    assert_eq!(report["page_count"], 3);
    assert_eq!(report["input_page_counts"], serde_json::json!([1, 2]));
    assert_eq!(report["bookmarks"], true);
    assert_eq!(report["output"], merged);
    assert!(std::path::Path::new(&merged).exists());

    let split_out = output_pdf("cli-split");
    let (ok, report, stderr) = run_json(&["split", &merged, "2", "-o", &split_out]);
    assert!(ok, "split failed: {stderr}");
    assert_eq!(report["page_count"], 1);
    assert_eq!(report["pages"], serde_json::json!([2]));

    // Malformed range: non-zero exit, token named on stderr, no JSON success.
    let (ok, _report, stderr) = run_json(&["split", &merged, "2-1", "-o", &split_out]);
    assert!(!ok, "2-1 must fail");
    assert!(stderr.contains("2-1"), "stderr: {stderr}");
}

#[test]
fn cli_rotate_encrypt_decrypt_roundtrip() {
    let src = fixture_pdf(
        "cli-enc-src",
        razorpdf_core::test_fixtures::single_col_clean_pdf(),
    );
    let rotated = output_pdf("cli-rotated");
    let (ok, report, stderr) = run_json(&["rotate", &src, "90", "-o", &rotated]);
    assert!(ok, "rotate failed: {stderr}");
    assert_eq!(report["degrees"], 90);
    assert_eq!(report["pages"], serde_json::json!([1]));

    let (ok, _report, stderr) = run_json(&["rotate", &src, "45", "-o", &rotated]);
    assert!(!ok, "45 degrees must fail");
    assert!(stderr.contains("45"), "stderr: {stderr}");

    let enc = output_pdf("cli-enc");
    let (ok, report, stderr) =
        run_json(&["encrypt", &src, "-o", &enc, "--user-password", "cli-secret"]);
    assert!(ok, "encrypt failed: {stderr}");
    assert_eq!(report["output"], enc);
    assert!(!format!("{report}").contains("cli-secret"));

    let dec = output_pdf("cli-dec");
    let (ok, _report, stderr) =
        run_json(&["decrypt", &enc, "-o", &dec, "--password", "cli-secret"]);
    assert!(ok, "decrypt failed: {stderr}");
    assert!(!stderr.contains("cli-secret"));

    let (ok, _report, stderr) = run_json(&["decrypt", &enc, "-o", &dec, "--password", "cli-wrong"]);
    assert!(!ok, "wrong password must fail");
    assert!(
        !stderr.contains("cli-wrong"),
        "stderr leaked password: {stderr}"
    );
}

#[test]
fn cli_stamp_watermark_fields_fillform_roundtrip() {
    let src = fixture_pdf(
        "cli-p2-src",
        razorpdf_core::test_fixtures::split_paragraph_pdf(),
    );
    let stamp_src = fixture_pdf(
        "cli-p2-stamp-src",
        razorpdf_core::test_fixtures::single_col_clean_pdf(),
    );
    let form_src = fixture_pdf(
        "cli-p2-form",
        razorpdf_core::test_fixtures::annotated_form_pdf(),
    );

    // Text stamp on page 2 only.
    let stamped = output_pdf("cli-p2-stamped");
    let (ok, report, stderr) = run_json(&[
        "stamp",
        &src,
        "-o",
        &stamped,
        "--text",
        "CLISTAMP",
        "--page",
        "2",
        "--x",
        "72",
        "--y",
        "700",
        "--font-size",
        "18",
        "--opacity",
        "0.5",
        "--color",
        "#ff0000",
        "--font",
        "Helvetica-Bold",
    ]);
    assert!(ok, "stamp failed: {stderr}");
    assert_eq!(report["page_count"], 2);
    assert_eq!(report["pages"], serde_json::json!([2]));
    assert_eq!(report["output"], stamped);
    assert!(std::path::Path::new(&stamped).exists());

    // Both --text and --image: non-zero exit naming the choice.
    let (ok, _report, stderr) = run_json(&[
        "stamp",
        &src,
        "-o",
        &stamped,
        "--text",
        "X",
        "--image",
        "/nonexistent.png",
    ]);
    assert!(!ok, "text+image must fail");
    assert!(stderr.contains("exactly one"), "stderr: {stderr}");

    // Watermark keeps the page count.
    let wm = output_pdf("cli-p2-wm");
    let (ok, report, stderr) = run_json(&["watermark", &src, "-o", &wm, "--stamp", &stamp_src]);
    assert!(ok, "watermark failed: {stderr}");
    assert_eq!(report["page_count"], 2);
    assert!(std::path::Path::new(&wm).exists());

    // Fields listing on the annotated-form fixture.
    let (ok, report, stderr) = run_json(&["fields", &form_src]);
    assert!(ok, "fields failed: {stderr}");
    let fields = report["fields"].as_array().expect("fields array");
    assert!(!fields.is_empty(), "{report}");
    let fullname = fields
        .iter()
        .find(|f| f["name"] == "FullName")
        .unwrap_or_else(|| panic!("FullName missing: {report}"));
    assert_eq!(fullname["type"], "text");
    assert_eq!(fullname["value"], "Ada Lovelace");

    // Fill from a values JSON file, then list shows the new value.
    let dir = std::env::temp_dir().join("razorpdf-cli-wire");
    let values_path = dir.join("cli-p2-values.json");
    std::fs::write(
        &values_path,
        r#"{"FullName": "CLI User", "Subscribe": true}"#,
    )
    .expect("write values");
    let filled = output_pdf("cli-p2-filled");
    let (ok, report, stderr) = run_json(&[
        "fill-form",
        &form_src,
        "-o",
        &filled,
        "--values",
        values_path.to_str().expect("values path"),
    ]);
    assert!(ok, "fill-form failed: {stderr}");
    assert_eq!(report["filled"], 2);
    let (ok, report, stderr) = run_json(&["fields", &filled]);
    assert!(ok, "fields after fill failed: {stderr}");
    let fields = report["fields"].as_array().expect("fields array");
    let fullname = fields
        .iter()
        .find(|f| f["name"] == "FullName")
        .unwrap_or_else(|| panic!("FullName missing after fill: {report}"));
    assert_eq!(fullname["value"], "CLI User");

    // Unknown field: non-zero exit naming it.
    std::fs::write(&values_path, r#"{"NoSuchField": "x"}"#).expect("write bad values");
    let (ok, _report, stderr) = run_json(&[
        "fill-form",
        &form_src,
        "-o",
        &filled,
        "--values",
        values_path.to_str().expect("values path"),
    ]);
    assert!(!ok, "unknown field must fail");
    assert!(stderr.contains("NoSuchField"), "stderr: {stderr}");

    // Flatten: zero fields remain.
    std::fs::write(
        &values_path,
        r#"{"FullName": "Flat77", "Subscribe": false}"#,
    )
    .expect("write flatten values");
    let flat = output_pdf("cli-p2-flat");
    let (ok, _report, stderr) = run_json(&[
        "fill-form",
        &form_src,
        "-o",
        &flat,
        "--values",
        values_path.to_str().expect("values path"),
        "--flatten",
    ]);
    assert!(ok, "flatten failed: {stderr}");
    let (ok, report, stderr) = run_json(&["fields", &flat]);
    assert!(ok, "fields after flatten failed: {stderr}");
    assert_eq!(
        report["fields"].as_array().expect("fields array").len(),
        0,
        "{report}"
    );
}

#[test]
fn cli_replace_text_and_redraw_gate() {
    let src = fixture_pdf(
        "cli-p3-draft",
        razorpdf_core::test_fixtures::draft_status_pdf(),
    );
    let replaced = output_pdf("cli-p3-replaced");
    let (ok, report, stderr) = run_json(&[
        "replace-text",
        &src,
        "-o",
        &replaced,
        "--rule",
        "DRAFT=>FINAL",
        "--page",
        "1",
        "--json",
    ]);
    assert!(ok, "replace-text failed: {stderr}");
    assert_eq!(report["replaced"].as_array().expect("replaced").len(), 1);
    assert_eq!(report["replaced"][0]["page"], 1);
    assert!(report["replaced"][0]["bbox"].is_array());
    assert!(std::path::Path::new(&replaced).exists());

    // Malformed rule (no =>): non-zero exit naming the rule.
    let (ok, _report, stderr) =
        run_json(&["replace-text", &src, "-o", &replaced, "--rule", "NOSEP"]);
    assert!(!ok, "NOSEP rule must fail");
    assert!(stderr.contains("NOSEP"), "stderr: {stderr}");

    // Redraw without --image-response: capability gate, non-zero exit,
    // and the error names the missing declaration (no network call).
    let redrawn = output_pdf("cli-p3-redrawn");
    let (ok, _report, stderr) = run_json(&[
        "redraw",
        &src,
        "-o",
        &redrawn,
        "--page",
        "1",
        "--instruction",
        "make it blue",
        "--vlm-url",
        "http://127.0.0.1:9/unused",
        "--vlm-model",
        "mock-image-model",
    ]);
    assert!(!ok, "redraw without --image-response must fail");
    assert!(stderr.contains("image_response"), "stderr: {stderr}");
}
