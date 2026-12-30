"""Binding smoke tests (stdlib only, no pytest needed).

Setup (from the workspace root):
    cargo build -p razorpdf-py
    cargo run -q -p razorpdf-core --example dump_fixtures -- /tmp/razorpdf-fx
    cp target/debug/librazorpdf.so /tmp/razorpdf-pytest/razorpdf.so

Run:
    PYTHONPATH=/tmp/razorpdf-pytest FIXTURES=/tmp/razorpdf-fx python3.12 tests/test_bindings.py
    (use the Python matching PYO3_PYTHON in .cargo/config.toml)
"""

import concurrent.futures as futures
import os
import sys

FIXTURES = os.environ.get("FIXTURES", "/tmp/razorpdf-fx")


def fixture(name):
    path = os.path.join(FIXTURES, name + ".pdf")
    assert os.path.exists(path), f"missing fixture: {path}"
    return path


def test_parse_file_shape():
    import razorpdf

    doc = razorpdf.parse_file(fixture("single_col_clean"))
    assert isinstance(doc, dict), type(doc)
    for key in (
        "source_path",
        "total_pages",
        "fast_path_pages",
        "vlm_fallback_regions",
        "elapsed_ms",
        "markdown",
        "chunks",
    ):
        assert key in doc, f"missing key {key}"
    assert doc["total_pages"] == 1
    assert doc["fast_path_pages"] == 1
    assert doc["vlm_fallback_regions"] == 0
    assert len(doc["chunks"]) == 17
    first, second = doc["chunks"][0], doc["chunks"][2]
    assert first["breadcrumb"] == []
    assert second["breadcrumb"] == ["RazorPDF Benchmark Document", "1. Introduction"]
    for chunk in doc["chunks"]:
        assert chunk["markdown"].strip(), chunk["chunk_id"]
        box = chunk["bbox"]
        assert box["x0"] <= box["x1"] and box["y0"] <= box["y1"]
        assert chunk["token_estimate"] > 0


def test_to_markdown():
    import razorpdf

    md = razorpdf.to_markdown(fixture("bordered_table"))
    assert isinstance(md, str)
    assert "# Quarterly Sales" in md
    assert "| Name | Qty | Price |" in md
    assert "| Milk | 2 | 3.10 |" in md


def test_to_markdown_invalid_ocr_env_raises():
    import razorpdf

    previous = os.environ.get("RAZORPDF_OCR")
    os.environ["RAZORPDF_OCR"] = "tessearct"
    try:
        razorpdf.to_markdown(fixture("bordered_table"))
    except ValueError as exc:
        message = str(exc)
        assert "RAZORPDF_OCR" in message, message
        assert "tessearct" in message, message
        assert "'none'" in message and "'tesseract'" in message, message
    else:
        raise AssertionError("expected ValueError for invalid RAZORPDF_OCR")
    finally:
        if previous is None:
            os.environ.pop("RAZORPDF_OCR", None)
        else:
            os.environ["RAZORPDF_OCR"] = previous


def _neighbour_calls(path):
    import razorpdf

    return {
        "search_chunks": lambda: razorpdf.search_chunks(path, "Quarterly"),
        "extract_schema": lambda: razorpdf.extract_schema(
            path, '{"type": "object", "properties": {"title": {"type": "string"}}}'
        ),
        "diff_pdfs": lambda: razorpdf.diff_pdfs(path, path),
        "to_columnar_dict": lambda: razorpdf.to_columnar_dict(path),
        "to_jsonl": lambda: razorpdf.to_jsonl(path),
    }


def _with_ocr_env(value, fn):
    previous = os.environ.get("RAZORPDF_OCR")
    os.environ["RAZORPDF_OCR"] = value
    try:
        return fn()
    finally:
        if previous is None:
            os.environ.pop("RAZORPDF_OCR", None)
        else:
            os.environ["RAZORPDF_OCR"] = previous


def _without_ocr_env(fn):
    previous = os.environ.pop("RAZORPDF_OCR", None)
    try:
        return fn()
    finally:
        if previous is not None:
            os.environ["RAZORPDF_OCR"] = previous


def test_neighbours_invalid_ocr_env_raises():
    import razorpdf

    path = fixture("bordered_table")
    for name, call in _neighbour_calls(path).items():
        def check(call=call):
            try:
                call()
            except (ValueError, RuntimeError) as exc:
                message = str(exc)
                assert "RAZORPDF_OCR" in message, (name, message)
                assert "tessearct" in message, (name, message)
                assert "'none'" in message and "'tesseract'" in message, (name, message)
            else:
                raise AssertionError(f"{name}: expected error for invalid RAZORPDF_OCR")

        _with_ocr_env("tessearct", check)


def test_neighbours_valid_or_explicit_ocr_env_ok():
    import razorpdf

    path = fixture("bordered_table")
    # A valid env value leaves the neighbours untouched.
    jsonl = _with_ocr_env("none", lambda: razorpdf.to_jsonl(path))
    assert isinstance(jsonl, str)
    assert _with_ocr_env(" NONE ", lambda: razorpdf.to_jsonl(path)) == jsonl
    # An empty/whitespace-only env value resolves like unset: Compose
    # files commonly template RAZORPDF_OCR to "". Non-empty invalid and
    # non-UTF8 values stay fatal (see the tests above/below).
    unset = _without_ocr_env(lambda: razorpdf.to_jsonl(path))
    assert isinstance(unset, str) and unset.strip(), "unset baseline produced no output"
    assert jsonl == unset, "'none' must match the unset default"
    assert _with_ocr_env("", lambda: razorpdf.to_jsonl(path)) == unset
    assert _with_ocr_env("  \t ", lambda: razorpdf.to_jsonl(path)) == unset
    # An explicit ocr= still wins over an invalid env value.
    doc = _with_ocr_env(
        "tessearct",
        lambda: razorpdf.parse_file(path, ocr="none"),
    )
    assert doc["total_pages"] == 1


def test_non_utf8_ocr_env_raises():
    import razorpdf

    if not hasattr(os, "environb"):
        return
    previous = os.environb.get(b"RAZORPDF_OCR")
    os.environb[b"RAZORPDF_OCR"] = b"\xff\xfe"
    try:
        for name, call in (
            ("to_markdown", lambda: razorpdf.to_markdown(fixture("bordered_table"))),
            ("to_jsonl", lambda: razorpdf.to_jsonl(fixture("bordered_table"))),
        ):
            try:
                call()
            except (ValueError, RuntimeError) as exc:
                message = str(exc)
                assert "RAZORPDF_OCR" in message, (name, message)
                assert "'none'" in message and "'tesseract'" in message, (name, message)
            else:
                raise AssertionError(f"{name}: expected error for non-UTF8 RAZORPDF_OCR")
    finally:
        if previous is None:
            os.environb.pop(b"RAZORPDF_OCR", None)
        else:
            os.environb[b"RAZORPDF_OCR"] = previous


def test_messy_without_vlm_keeps_raw_text():
    import razorpdf

    doc = razorpdf.parse_file(fixture("messy_overlap_table"))
    assert doc["vlm_fallback_regions"] == 1
    assert doc["fast_path_pages"] == 0
    assert "Item0" in doc["markdown"]
    assert all(not c["parsed_by_vlm"] for c in doc["chunks"])


def test_missing_file_raises():
    import razorpdf

    try:
        razorpdf.parse_file("/tmp/razorpdf-definitely-missing.pdf")
    except RuntimeError as exc:
        assert "read /tmp/razorpdf-definitely-missing.pdf" in str(exc)
    else:
        raise AssertionError("expected RuntimeError")


def test_canvas_source_kwarg():
    import razorpdf

    for canvas in (None, "synthetic", "auto"):
        doc = razorpdf.parse_file(fixture("single_col_clean"), canvas_source=canvas)
        assert doc["total_pages"] == 1
        assert len(doc["chunks"]) == 17
    try:
        razorpdf.parse_file(fixture("single_col_clean"), canvas_source="bogus")
    except ValueError as exc:
        assert "canvas_source" in str(exc)
    else:
        raise AssertionError("expected ValueError")


def _hidden_field_pdf_bytes(name=b"SecretField", value=b"shh-value", rect=b"[72 620 272 640]", flags=b"36"):
    # Minimal one-page PDF whose only field is a text widget with
    # /F 36 (Print|NoView - hidden for flatten purposes, N14) by
    # default; pass name/value/rect/flags for other one-widget shapes.
    # Hand-assembled with a computed xref table.
    def stream_obj(dict_extra, body):
        head = f"<< {dict_extra} /Length {len(body)} >>\nstream\n".encode()
        return head + body + b"\nendstream"

    flag_part = b"/F " + flags + b" " if flags else b""
    objs = [
        b"<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [5 0 R] >> >>",
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R "
        b"/Annots [5 0 R] /Resources << /Font << /F1 6 0 R >> >> >>",
        stream_obj("", b"BT /F1 11 Tf 72 700 Td (Hidden page) Tj ET"),
        b"<< /Type /Annot /Subtype /Widget /FT /Tx /T (" + name + b") "
        b"/V (" + value + b") /Rect " + rect + b" " + flag_part +
        b"/DA (/Helv 12 Tf 0 g) /AP << /N 7 0 R >> >>",
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica "
        b"/Encoding /WinAnsiEncoding >>",
        stream_obj(
            "/Type /XObject /Subtype /Form /BBox [0 0 200 20] "
            "/Resources << /Font << /F1 6 0 R >> >>",
            b"BT /F1 11 Tf 2 5 Td (shh-value) Tj ET",
        ),
    ]
    out = bytearray(b"%PDF-1.7\n")
    offsets = []
    for i, obj in enumerate(objs, start=1):
        offsets.append(len(out))
        out += f"{i} 0 obj\n".encode() + obj + b"\nendobj\n"
    xref = len(out)
    out += f"xref\n0 {len(objs) + 1}\n0000000000 65535 f \n".encode()
    for offset in offsets:
        out += f"{offset:010d} 00000 n \n".encode()
    out += (
        f"trailer\n<< /Size {len(objs) + 1} /Root 1 0 R >>\n"
        f"startxref\n{xref}\n%%EOF\n"
    ).encode()
    return bytes(out)


def test_fill_form_flatten_reports_hidden_skipped():
    import razorpdf

    src = "/tmp/razorpdf-py-hidden.pdf"
    out = "/tmp/razorpdf-py-hidden-out.pdf"
    with open(src, "wb") as fh:
        fh.write(_hidden_field_pdf_bytes())
    # Non-vacuity: the fixture really carries the hidden field.
    before = razorpdf.form_fields(src)
    assert len(before) == 1, before
    assert before[0]["name"] == "SecretField", before

    result = razorpdf.fill_form(
        src, out, {"SecretField": "new-value"}, flatten=True
    )
    assert result["hidden_skipped"] == ["SecretField"], result
    assert result["unflattenable"] == [], result
    assert result["filled"] == 1, result
    assert result["flatten"] is True, result
    assert os.path.exists(out), result
    assert razorpdf.form_fields(out) == [], "flattened output keeps no fields"

    # Without flatten nothing is skipped: key present, empty list.
    result2 = razorpdf.fill_form(src, out, {"SecretField": "new-value"})
    assert result2["hidden_skipped"] == [], result2
    assert result2["unflattenable"] == [], result2


def test_fill_form_flatten_reports_unflattenable():
    import razorpdf

    # D8 residual surface: a valued, visible widget that cannot be
    # drawn (degenerate zero-width /Rect) is KEPT as a live field by
    # flatten and must be named in `unflattenable`.
    src = "/tmp/razorpdf-py-stuck.pdf"
    out = "/tmp/razorpdf-py-stuck-out.pdf"
    with open(src, "wb") as fh:
        fh.write(
            _hidden_field_pdf_bytes(
                name=b"StuckField",
                value=b"KeepMe99",
                rect=b"[72 620 72 640]",
                flags=b"",
            )
        )
    # Non-vacuity: the fixture really carries the valued field.
    before = razorpdf.form_fields(src)
    assert len(before) == 1, before
    assert before[0]["name"] == "StuckField", before
    assert before[0]["value"] == "KeepMe99", before

    result = razorpdf.fill_form(src, out, {"StuckField": "KeepMe99"}, flatten=True)
    assert result["unflattenable"] == ["StuckField"], result
    assert result["hidden_skipped"] == [], result
    assert result["filled"] == 1, result
    assert result["flatten"] is True, result
    assert os.path.exists(out), result
    # The kept field survives as a live field with its value.
    kept = razorpdf.form_fields(out)
    assert len(kept) == 1, kept
    assert kept[0]["name"] == "StuckField", kept
    assert kept[0]["value"] == "KeepMe99", kept

    # Without flatten nothing is kept back: key present, empty list.
    result2 = razorpdf.fill_form(src, out, {"StuckField": "KeepMe99"})
    assert result2["unflattenable"] == [], result2
    assert result2["hidden_skipped"] == [], result2


def test_threads_parse_concurrently():
    import razorpdf

    paths = [fixture("single_col_clean")] * 8
    with futures.ThreadPoolExecutor(max_workers=8) as pool:
        results = list(pool.map(razorpdf.to_markdown, paths))
    assert all(md.startswith("# RazorPDF Benchmark Document") for md in results)


def main():
    tests = [
        test_parse_file_shape,
        test_to_markdown,
        test_to_markdown_invalid_ocr_env_raises,
        test_neighbours_invalid_ocr_env_raises,
        test_neighbours_valid_or_explicit_ocr_env_ok,
        test_non_utf8_ocr_env_raises,
        test_messy_without_vlm_keeps_raw_text,
        test_missing_file_raises,
        test_canvas_source_kwarg,
        test_fill_form_flatten_reports_hidden_skipped,
        test_fill_form_flatten_reports_unflattenable,
        test_threads_parse_concurrently,
    ]
    for test in tests:
        test()
        print(f"ok - {test.__name__}")
    print(f"{len(tests)} binding tests passed")


if __name__ == "__main__":
    sys.exit(main())
