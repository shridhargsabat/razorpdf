//! Offline OCR (tesseract) provider gates: scanned-page resolution
//! through the shared VLM seam, graceful degradation when the binary
//! is absent, and unchanged default behaviour.
//!
//! The tesseract-present assertions guard at runtime: when the binary
//! is missing (CI runners may not install it) the same test asserts
//! the graceful `<!-- OCR skipped: … -->` path instead of failing.

use std::sync::Arc;

use razorpdf_core::{
    assembler, extractor, test_fixtures, triage,
    vlm::{NoVlmProvider, TesseractProvider},
    OcrMode, ParserConfig,
};

/// The fixture really is what the OCR tests think it is: zero text
/// spans and a page triage classifies as scanned. Without this guard
/// an OCR "pass" could be vacuous (text recovered from the text layer).
#[test]
fn scanned_fixture_is_image_only() {
    let pdf = test_fixtures::scanned_text_pdf();
    let pages = extractor::extract_document(&pdf, "scanned.pdf").expect("extract");
    assert_eq!(pages.len(), 1);
    assert!(pages[0].spans.is_empty(), "fixture must have no text spans");
    assert!(
        triage::is_scanned_page(&pages[0]),
        "fixture page must classify as scanned"
    );
}

/// Default behaviour is unchanged: with no OCR/VLM configured the
/// scanned region stays unresolved exactly as before this feature.
#[tokio::test]
async fn default_no_provider_leaves_region_unresolved() {
    let pdf = test_fixtures::scanned_text_pdf();
    let doc = assembler::assemble_document(
        &pdf,
        "scanned.pdf",
        &ParserConfig::default(),
        Arc::new(NoVlmProvider),
    )
    .await
    .expect("assemble");
    assert_eq!(doc.vlm_fallback_regions, 1);
    assert!(
        doc.markdown
            .contains("<!-- empty unresolved VLM region -->"),
        "default output changed:\n{}",
        doc.markdown
    );
}

/// With tesseract present the scanned page resolves to real text
/// containing the drawn word; without it the report carries the
/// explicit OCR-skipped reason (never a silent empty region).
#[tokio::test]
async fn tesseract_provider_resolves_scanned_page_or_skips_loudly() {
    let pdf = test_fixtures::scanned_text_pdf();
    let provider = TesseractProvider::with_defaults();
    let available = provider.is_available().await;
    let doc = assembler::assemble_document(
        &pdf,
        "scanned.pdf",
        &ParserConfig::default(),
        Arc::new(provider),
    )
    .await
    .expect("assemble");
    assert_eq!(doc.vlm_fallback_regions, 1);
    if available {
        assert!(
            doc.markdown.to_uppercase().contains("RAZOR"),
            "expected OCR'd word RAZOR, got:\n{}",
            doc.markdown
        );
        assert!(
            !doc.markdown.contains("empty unresolved"),
            "scanned region must resolve, got:\n{}",
            doc.markdown
        );
    } else {
        assert!(
            doc.markdown.contains("<!-- OCR skipped:"),
            "missing tesseract must surface a skipped reason, got:\n{}",
            doc.markdown
        );
        assert!(
            !doc.markdown.contains("empty unresolved"),
            "OCR failure must not degrade to the silent empty marker"
        );
    }
}

/// A bogus binary path surfaces the typed cause in the markdown
/// report (the assembler's OCR-skip surfacing), not an empty region.
#[tokio::test]
async fn missing_tesseract_binary_surfaces_reason_in_report() {
    let pdf = test_fixtures::scanned_text_pdf();
    let provider = TesseractProvider::new("/nonexistent/razorpdf-tesseract-missing", "eng", 5);
    let doc = assembler::assemble_document(
        &pdf,
        "scanned.pdf",
        &ParserConfig::default(),
        Arc::new(provider),
    )
    .await
    .expect("assemble");
    assert!(
        doc.markdown.contains("<!-- OCR skipped:"),
        "expected OCR-skipped report, got:\n{}",
        doc.markdown
    );
    assert!(
        doc.markdown.contains("razorpdf-tesseract-missing"),
        "report must name the missing binary, got:\n{}",
        doc.markdown
    );
    assert!(
        !doc.markdown.contains("empty unresolved"),
        "OCR failure must not degrade to the silent empty marker"
    );
}

#[test]
fn ocr_mode_parsing_and_explicit_resolution() {
    let cases = [
        ("none", OcrMode::None),
        ("tesseract", OcrMode::Tesseract),
        (" TESSERACT ", OcrMode::Tesseract),
        ("None", OcrMode::None),
    ];
    for (input, expected) in cases {
        assert_eq!(OcrMode::parse(input).expect("parse"), expected, "{input:?}");
        // An explicit flag always wins over env/default resolution.
        assert_eq!(
            OcrMode::resolve(Some(input)).expect("resolve"),
            expected,
            "{input:?}"
        );
    }
    let err = OcrMode::parse("tessearct").expect_err("must reject");
    assert!(err.contains("tessearct"), "{err}");
    assert!(err.contains("'none' or 'tesseract'"), "{err}");
}

/// Probe helper (manual only): writes the scanned fixture to a stable
/// temp path so CLI/MCP live probes can run against the real binary.
/// Run with `cargo test -p razorpdf-core --test ocr_provider -- --ignored`.
#[test]
#[ignore = "probe helper: writes fixture PDF to temp_dir for manual CLI/MCP probes"]
fn write_scanned_fixture_for_probes() {
    let path = std::env::temp_dir().join("razorpdf-scanned-fixture.pdf");
    std::fs::write(&path, test_fixtures::scanned_text_pdf()).expect("write fixture");
    println!("scanned fixture written to {}", path.display());
}
