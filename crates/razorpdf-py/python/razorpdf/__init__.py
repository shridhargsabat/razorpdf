"""razorpdf Python API (PyO3 bindings, built by maturin)."""

from razorpdf.razorpdf import (
    decrypt,
    diff_pdfs,
    encrypt,
    extract_schema,
    merge,
    parse_file,
    rotate,
    split,
    render_citation,
    search_chunks,
    to_columnar_dict,
    to_jsonl,
    to_markdown,
)

__all__ = [
    "parse_file",
    "render_citation",
    "search_chunks",
    "to_markdown",
    "extract_schema",
    "diff_pdfs",
    "to_columnar_dict",
    "to_jsonl",
    "merge",
    "split",
    "rotate",
    "encrypt",
    "decrypt",
]
