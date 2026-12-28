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
