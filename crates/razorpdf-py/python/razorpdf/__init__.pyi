"""PEP 561 type stubs for the razorpdf extension module."""

from typing import Any

def parse_file(
    path: str,
    vlm_url: str | None = ...,
    canvas_source: str | None = ...,
    stitch_pages: bool = ...,
    use_cache: bool = ...,
    ocr: str | None = ...,
) -> dict[str, Any]:
    """Parse a PDF into a grounded document dict.

    Keys: `source_path`, `total_pages`, `fast_path_pages`,
    `vlm_fallback_regions`, `elapsed_ms`, `markdown`, `chunks` (each with
    `chunk_id`, `page_index`, `bbox`, `breadcrumb`, `markdown`,
    `token_estimate`, `parsed_by_vlm`, `page_spans`, `footnotes`),
    `form_fields`, `footnotes`. `ocr` selects the offline OCR provider
    for scanned regions: `"tesseract"` (local tesseract CLI, wins over
    `vlm_url`), `"none"`, or `None` for `RAZORPDF_OCR`.
    """
    ...

def to_markdown(
    path: str,
    stitch_pages: bool = ...,
    use_cache: bool = ...,
) -> str:
    """Convert a PDF file to Markdown (footnotes appended as `[^n]` defs)."""
    ...

def search_chunks(
    path: str,
    query: str,
    top_k: int = ...,
) -> list[dict[str, Any]]:
    """BM25 + phrase-match retrieval over grounded chunks.

    Returns `[{chunk_id, page (1-based), bbox, section_path, score,
    markdown}]`, best first.
    """
    ...

def render_citation(
    path: str,
    page: int,
    bbox: list[float],
    canvas_source: str | None = ...,
) -> bytes:
    """Render a highlighted citation crop of a page region as WebP bytes.

    `page` is 1-based; `bbox` is `[x0, y0, x1, y1]` in PDF points.
    """
    ...

def extract_schema(path: str, schema_json: str) -> dict[str, Any]:
    """Extract structured JSON matching a JSON Schema document.

    `schema_json` is a JSON object string with `properties` (and optional
    `required`). Returns `{data, provenance, overall_confidence}` where
    each provenance entry carries `field_name`, `value`, `confidence`,
    `page`, `bbox`, and `source`.
    """
    ...

def diff_pdfs(old_path: str, new_path: str) -> dict[str, Any]:
    """Compare two PDF revisions block-by-block.

    Returns the structured diff (`blocks`, `unchanged`, `modified`,
    `added`, `removed`) plus a `markdown_diff` redline summary.
    """
    ...

def to_columnar_dict(path: str) -> dict[str, list[Any]]:
    """Export chunks as a columnar dict of aligned lists.

    Keys: `chunk_id`, `page`, `bbox_x0`, `bbox_y0`, `bbox_x1`, `bbox_y1`,
    `token_count`, `triage_score`, `block_kind`, `section_path`, `text`.
    Ready for `polars.from_dict` or `pyarrow.Table.from_pydict`.
    """
    ...

def to_jsonl(path: str) -> str:
    """Render grounded chunks as newline-delimited JSON (one record/line)."""
    ...

def merge(
    paths: list[str],
    output: str,
    bookmarks: bool = ...,
) -> dict[str, Any]:
    """Merge PDFs in order into one output file.

    Returns `{output, page_count, input_page_counts, bookmarks}`.
    """
    ...

def split(
    path: str,
    ranges: str,
    output: str,
    rotate: int | None = ...,
) -> dict[str, Any]:
    """Extract 1-based page ranges from a PDF into an output file.

    Returns `{output, page_count, pages}`.
    """
    ...

def rotate(
    path: str,
    output: str,
    degrees: int = ...,
    pages: str | None = ...,
) -> dict[str, Any]:
    """Rotate pages by 90, 180 or 270 degrees (added to existing /Rotate).

    Returns `{output, page_count, pages, degrees}`.
    """
    ...

def encrypt(
    path: str,
    output: str,
    user_password: str,
    owner_password: str | None = ...,
) -> dict[str, Any]:
    """AES-256 encrypt a PDF into an output file. Returns `{output}`."""
    ...

def decrypt(
    path: str,
    output: str,
    password: str,
) -> dict[str, Any]:
    """Decrypt an encrypted PDF into an output file. Returns `{output}`."""
    ...

def stamp(
    path: str,
    output: str,
    text: str | None = ...,
    image: str | None = ...,
    page: str | None = ...,
    x: float = ...,
    y: float = ...,
    font_size: float = ...,
    rotation: float = ...,
    opacity: float = ...,
    color: tuple[float, float, float] | None = ...,
    font: str = ...,
    width: float = ...,
    height: float = ...,
) -> dict[str, Any]:
    """Stamp text or an image onto PDF pages. Returns `{output, page_count, pages}`."""
    ...

def watermark(
    path: str,
    output: str,
    stamp_pdf: str,
    under: bool = ...,
) -> dict[str, Any]:
    """Overlay/underlay a one-page stamp PDF on every page."""
    ...

def form_fields(path: str) -> list[dict[str, Any]]:
    """List AcroForm fields (`name`, `type`, `value`, `page`, `bbox`)."""
    ...

def fill_form(
    path: str,
    output: str,
    values: dict[str, str | bool],
    flatten: bool = ...,
) -> dict[str, Any]:
    """Fill AcroForm fields by name. Returns `{output, flatten, filled}`."""
    ...

def replace_text(
    path: str,
    output: str,
    rules: list[str],
    page: str | None = ...,
    font_size: float | None = ...,
    fill: tuple[float, float, float] | None = ...,
) -> dict[str, Any]:
    """Redact-and-retype text occurrences (bbox-based; rules are
    `"find=>replace"` strings). Returns `{output, replaced, overflowed,
    skipped}`."""
    ...

def redraw_page(
    path: str,
    output: str,
    page: int,
    instruction: str,
    vlm_url: str | None = ...,
    vlm_model: str | None = ...,
    api_key: str | None = ...,
    image_response: bool = ...,
    ocr: bool = ...,
    dpi: int = ...,
) -> dict[str, Any]:
    """Redraw one page via an image-capable VLM endpoint (experimental).
    Returns `{output, page, ocr, ocr_detail, image_bytes, width_px,
    height_px}`."""
    ...
