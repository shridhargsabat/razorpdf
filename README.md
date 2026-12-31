# razorpdf — Hybrid Geometric PDF Parser for RAG & MCP

[![CI](https://github.com/shridhargsabat/razorpdf/actions/workflows/ci.yml/badge.svg)](https://github.com/shridhargsabat/razorpdf/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](https://github.com/shridhargsabat/razorpdf/blob/main/LICENSE)
[![PyPI](https://img.shields.io/pypi/v/razorpdf.svg)](https://pypi.org/project/razorpdf/)
[![crates.io](https://img.shields.io/crates/v/razorpdf.svg)](https://crates.io/crates/razorpdf)
[![Rust](https://img.shields.io/badge/rust-stable-orange.svg)](https://github.com/shridhargsabat/razorpdf)
[![Python](https://img.shields.io/badge/python-3.10%2B-blue.svg)](https://github.com/shridhargsabat/razorpdf/tree/main/crates/razorpdf-py)
[![M8ven Score](https://m8ven.ai/badge/mcp/shridhargsabat-razorpdf-yhjx8t)](https://m8ven.ai/mcp/shridhargsabat-razorpdf-yhjx8t?s=readme)

**Ultra-fast, local-first PDF parser: PDFs in, clean LLM-ready Markdown plus grounded RAG chunks out.**

Deterministic Rust geometry handles the easy 90%+ of document layouts in microseconds per page (`16,720 pages/sec` on synthetic benchmarks; `339 pages/sec` across real arXiv papers and tax invoices). Only genuinely messy sub-page regions ($S(R) \ge 0.45$) ever get cropped to WebP and sent to a Vision Language Model (VLM).

![razorpdf demo: Table 1 of "Attention Is All You Need" with triage boxes, the extracted Markdown table, and the grounded chunk JSON](docs/assets/hero-demo.png)

## Try it in 30 seconds

```bash
pip install razorpdf          # Python 3.10+, prebuilt wheels, no Rust needed
cargo install razorpdf        # CLI + MCP server from source
```

```python
import razorpdf
doc = razorpdf.parse_file("paper.pdf")   # -> {"markdown": ..., "chunks": [...]}
```

Prefer a binary? Grab one from [Releases](https://github.com/shridhargsabat/razorpdf/releases) (Linux shown):

```bash
curl -L -o razorpdf.tar.gz https://github.com/shridhargsabat/razorpdf/releases/download/v0.4.12/razorpdf-v0.4.12-x86_64-unknown-linux-gnu.tar.gz
tar xzf razorpdf.tar.gz && ./razorpdf parse paper.pdf -o paper.md --json paper.json
```

Or run the container (builds once, then parse + MCP server included):

```bash
git clone https://github.com/shridhargsabat/razorpdf.git && cd razorpdf
docker compose run --rm parse   # samples/invoice.pdf -> ./out/invoice.{md,json}
```

Prefer a prebuilt image? Each release publishes to GHCR:

```bash
docker run --rm -v ./samples:/work:ro ghcr.io/shridhargsabat/razorpdf:latest \
  parse /work/invoice.pdf
```

No Docker either? Try it in your browser:

[![Open In Colab](https://colab.research.google.com/assets/colab-badge.svg)](https://colab.research.google.com/github/shridhargsabat/razorpdf/blob/main/docs/notebook/razorpdf_quickstart.ipynb)

## Why razorpdf?

Most PDF pipelines force an expensive tradeoff: flat text extractors mangle multi-column papers and borderless tables, while full-page vision/OCR pipelines burn seconds and thousands of image tokens on simple text pages. `razorpdf` combines both worlds:

| Capability | Flat Text Extractors (`pypdf`, `pdfminer`, `pymupdf`) | Full-Page VLM / OCR Pipelines | `razorpdf` (Hybrid Geometry + Sub-Page VLM) |
| :--- | :--- | :--- | :--- |
| **Throughput (117-page wild suite)** | 15–828 pages/sec (flat text only; fastest has fidelity gaps — see below) | < 1–5 pages/sec | **339 pages/sec (345 ms total) + tables as structure** |
| **Multi-column reading order** | Often interleaved across columns | Accurate (high latency) | **Deterministic recursive XY-cut** |
| **Table structure recovery** | Flattened into plain text lines | Full-page image inference | **R-tree vector grid + sub-page VLM fallback** |
| **VLM token cost** | Zero | Every page rendered & billed | **Cropped WebP of failing BBox only** |
| **Grounded RAG citations** | Page number only | Often ungrounded Markdown | **`page_index` + `{x0, y0, x1, y1}` bbox + breadcrumb trail** |
| **Offline operation** | Yes | Requires GPU / API | **Offline by default (graceful raw-text fallback)** |

### Why sub-page VLM wins on cost

Full-page vision pipelines pay image tokens for every page. `razorpdf` pays zero for geometric pages and only a small crop for the rest — measured on the wild suite:

| Input to the VLM | Pixels (150 dpi) | GPT-4o image tokens | Share of wild pages |
| :--- | ---: | ---: | :--- |
| Full page | 1241 × 1754 | 2,125 | — (what full-page pipelines send) |
| Full page, downscaled to 1024 px | 1024 × 1447 | 1,105 | — |
| **Sub-page crop** (financial table + 8 pt pad) | 1000 × 154 | **425** | 48 regions / 117 pages need any VLM |
| Pure-geometry page (both invoices) | — | **0** | majority of pages |

At typical frontier-VLM image pricing (~$2.50/1M input tokens, illustrative), that is ~$0.0053 per full-res page vs ~$0.0011 per crop — and geometry itself runs in ~60 µs/page with no model at all.

## What You Get Out

Pass any PDF via CLI, Python, or MCP and receive both structured Markdown and grounded RAG chunks with exact bounding boxes, heading hierarchies, token counts, and provenance flags:

```json
{
  "total_pages": 15,
  "markdown": "# Attention Is All You Need\n\n...",
  "chunks": [
    {
      "chunk_id": "p5-005",
      "page_index": 5,
      "bbox": {"x0": 124.5, "y0": 137.2, "x1": 468.0, "y1": 181.4},
      "breadcrumb": ["Attention Is All You Need", "3 Model Architecture"],
      "markdown": "| Self-Attention | O(n2 ·d) | O(1) | O(1) |\n| --- | ...",
      "token_estimate": 57,
      "parsed_by_vlm": false,
      "page_spans": [{"page": 5, "bbox": {"x0": 124.5, "y0": 137.2, "x1": 468.0, "y1": 181.4}}]
    }
  ]
}
```

## Architecture

```text
PDF bytes
    │
    ▼
┌─────────┐   lopdf (pure Rust, rayon page-parallel)
│ EXTRACT │─── TextSpan + VectorSegment + image bboxes (top-left coords)
└─────────┘
    │
    ▼
┌──────────┐  line merge -> XY-cut reading order -> vector table grids
│ GEOMETRY │── multi-column safe, zero model calls
└──────────┘
    │
    ▼
┌────────┐  S(R) = min(1, 0.40·poverlap + 0.35·ptables + 0.25·pvectors)
│ TRIAGE │── fast path (< 0.45) or padded sub-page VLM region
└────────┘
    │
    │ WebP crop of BBox only (never full pages)
    ▼
┌─────┐  OpenAI / Gemini / Ollama / any OpenAI-compatible endpoint
│ VLM │── bounded concurrency, per-region failure tolerance
└─────┘
    │  │
    ▼  ▼
┌──────────┐ reading-order Markdown + chunks with
│ ASSEMBLE │── `{x0,y0,x1,y1}` bboxes + breadcrumb trails
└──────────┘
```

* **Fast path is pure geometry:** Line merging, recursive XY-cut, and R-tree vector-table reconstruction run in parallel across cores with zero model calls.
* **VLM fallback is sub-page:** Only the failing BBox is cropped to WebP and sent — a messy borderless table costs one small image crop, not a full-page render.
* **Chunks are grounded:** Every chunk carries its `chunk_id`, `page_index`, `bbox` (`{x0, y0, x1, y1}` in PDF points), heading `breadcrumb` trail, `token_estimate`, the `parsed_by_vlm` provenance flag, and multi-page `page_spans` for stitched content.
* **Offline by default:** No network calls run in tests or on the fast path. Without `--vlm-url` or `--mock-vlm`, messy regions keep their raw geometric text so content is never dropped silently.

## Quickstart

![razorpdf CLI demo: parsing a GST invoice to a Markdown table and a grounded JSON chunk](docs/assets/demo.gif)

### 1. CLI (Rust)

```bash
cargo install razorpdf

# Parse a PDF to Markdown (stdout or file) plus grounded JSON chunks
razorpdf parse paper.pdf -o paper.md --json paper.json

# Inspect per-page spans, vectors, lines, tables, S(R) triage scores, and fallback regions
razorpdf inspect paper.pdf

# Route messy sub-page regions to local Ollama (or any OpenAI-compatible VLM endpoint)
razorpdf parse scan.pdf --vlm-url http://localhost:11434/v1/chat/completions

# Run an offline demo of the VLM fallback path using the deterministic mock provider
razorpdf parse messy.pdf --mock-vlm

# Resolve scanned pages fully offline with the local tesseract CLI (no API key, no network)
razorpdf parse scan.pdf --ocr tesseract

# Structured extraction, revision diffs, and JSONL chunk streams
razorpdf schema invoice.pdf --schema '{"type":"object","properties":{"total":{"type":"number"}}}'
razorpdf diff old.pdf new.pdf
razorpdf jsonl paper.pdf -o chunks.jsonl
```

From source: `git clone https://github.com/shridhargsabat/razorpdf.git && cd razorpdf && cargo build --release -p razorpdf`.

### 2. Python Bindings

`razorpdf` provides native Rust bindings via PyO3/maturin and releases the Python GIL during parsing so thread pools scale cleanly across CPU cores.

```bash
pip install razorpdf   # prebuilt abi3 wheels for Linux/macOS/Windows, Python 3.10+
```

```python
import razorpdf

# Full grounded document (dict with 'markdown' and 'chunks')
doc = razorpdf.parse_file("paper.pdf")
print(doc["markdown"][:500])
print(doc["chunks"][0]["bbox"], doc["chunks"][0]["breadcrumb"])

# Fast Markdown-only extraction (str)
md = razorpdf.to_markdown("paper.pdf")

# Route high-entropy regions to a local or cloud OpenAI-compatible VLM
doc = razorpdf.parse_file(
    "scan.pdf",
    vlm_url="http://localhost:11434/v1/chat/completions"
)

# Options: stitch_pages=True joins tables/paragraphs split across pages;
# use_cache=True reuses blake3-keyed VLM responses across runs
doc = razorpdf.parse_file("long.pdf", stitch_pages=True, use_cache=True)

# BM25 + phrase retrieval over grounded chunks (offline, no VLM)
hits = razorpdf.search_chunks("paper.pdf", "attention", top_k=5)
print(hits[0]["chunk_id"], hits[0]["page"], hits[0]["score"])

# Highlighted citation crop of any region as WebP bytes (page is 1-based)
webp = razorpdf.render_citation("paper.pdf", 1, [72.0, 100.0, 540.0, 200.0])
open("cite.webp", "wb").write(webp)

# Structured extraction into any JSON Schema (per-field bbox provenance)
import json
schema = json.dumps({"type": "object", "properties": {"total": {"type": "number"}}})
result = razorpdf.extract_schema("invoice.pdf", schema)
print(result["data"], result["overall_confidence"])

# Revision diff, columnar export, and JSONL streaming
diff = razorpdf.diff_pdfs("old.pdf", "new.pdf")
batch = razorpdf.to_columnar_dict("paper.pdf")  # polars.from_dict(batch)
jsonl = razorpdf.to_jsonl("paper.pdf")
```

From source: `cd crates/razorpdf-py && pip install maturin && maturin develop --release`.

### 3. MCP Server (Claude Code / OpenCode / Hermes)

`razorpdf` includes a built-in Model Context Protocol (MCP) JSON-RPC 2.0 server over `stdio` exposing twenty-one tools: `parse_pdf`, `inspect_pdf_layout`, and `extract_pdf_tables`, plus progressive-disclosure tools `get_pdf_toc` (outline + per-page complexity scores), `search_pdf_chunks` (offline BM25 retrieval with bboxes), `read_pdf_page_range` (1-based page slices), `render_pdf_region` (WebP image blocks with citation highlights), `extract_pdf_schema` (structured JSON + field provenance), `diff_pdfs` (revision redlines), `extract_pdf_annotations_and_forms` (links, form fields, footnotes), and the editing tools `merge_pdfs`, `split_pdf`, `rotate_pdf_pages`, `encrypt_pdf`, `decrypt_pdf`, `stamp_pdf`, `add_pdf_watermark`, `list_pdf_form_fields`, `fill_pdf_form`, `replace_pdf_text`, and `redraw_pdf_page` (see **Editing** below). Parsed documents are cached in memory by path + mtime, so follow-up calls on the same PDF answer in milliseconds.

**Claude Code:**

```bash
claude mcp add razorpdf /path/to/razorpdf/target/release/razorpdf mcp
```

**OpenCode (`opencode.json`):**

```json
{
  "mcp": {
    "razorpdf": {
      "type": "local",
      "command": ["/path/to/razorpdf/target/release/razorpdf", "mcp"]
    }
  }
}
```

**Generic MCP / Hermes (`stdio` configuration):**

```json
{
  "name": "razorpdf",
  "transport": "stdio",
  "command": "/path/to/razorpdf/target/release/razorpdf",
  "args": ["mcp"]
}
```

**Example round-trip over `stdio`:**

```bash
echo '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"parse_pdf","arguments":{"path":"paper.pdf"}}}' | ./target/release/razorpdf mcp
```

```json
{
  "jsonrpc": "2.0",
  "id": 1,
  "result": {
    "content": [
      {
        "type": "text",
        "text": "{\"total_pages\":1,\"markdown\":\"# Sample Document\\n...\",\"chunks\":[{\"chunk_id\":\"p0-000\",\"page_index\":0,\"bbox\":{\"x0\":72.0,\"y0\":72.0,\"x1\":540.0,\"y1\":120.0},\"breadcrumb\":[\"Sample Document\"],\"parsed_by_vlm\":false}]}"
      }
    ]
  }
}
```

### 4. More ways to try

* **Gradio demo / HF Space:** `demo/` is a Space-ready app (upload a PDF, get Markdown + chunks + bbox view) — see `demo/README.md`.
* **Notebook:** [`docs/notebook/razorpdf_quickstart.ipynb`](docs/notebook/razorpdf_quickstart.ipynb) (Colab badge above).
* **RAG frameworks:** [`docs/integrations.md`](docs/integrations.md) — LangChain loader (tested, in `demo/`) + LlamaIndex snippet.
* **VLM providers:** [`docs/vlm-providers.md`](docs/vlm-providers.md) — Ollama, OpenAI, Gemini, and any OpenAI-compatible endpoint.

## Editing

`razorpdf-edit` (crate `razorpdf_edit`) provides structural PDF operations —
merge, split, rotate, and AES-256 encrypt/decrypt — plus imaging stamps
(text, images, watermarks), AcroForm field listing/filling, and two text
operations (below) — on the CLI, as MCP tools, and in Python. Page ranges are always **1-based** (`1-3,7,9-`).
Editing commands print one JSON report per run to stdout; errors go to
stderr with a non-zero exit, and passwords are never echoed.

```bash
# Merge in order, one outline bookmark per input file
razorpdf merge chapter1.pdf chapter2.pdf -o book.pdf --bookmarks
# -> {"output":"book.pdf","page_count":42,...}

# Keep pages 1-3, 7 and 9 onwards (1-based), rotating kept pages 90 degrees
razorpdf split book.pdf "1-3,7,9-" -o excerpt.pdf --rotate 90

# Rotate pages 2-4 by 180 degrees (added to any existing /Rotate)
razorpdf rotate book.pdf 180 -o rotated.pdf --pages "2-4"

# AES-256 encrypt / decrypt (owner password defaults to the user password).
# Prefer stdin or an env var: a password passed as a flag is visible in the
# process list and prints a warning. Precedence is stdin > flag > env
# (RAZORPDF_USER_PASSWORD / RAZORPDF_OWNER_PASSWORD for encrypt,
# RAZORPDF_PASSWORD for decrypt); an empty env var counts as unset.
printf '%s\n' "$PW" | razorpdf encrypt book.pdf -o book.locked.pdf --user-password-stdin
printf '%s\n' "$PW" | razorpdf decrypt book.locked.pdf -o book.open.pdf --password-stdin
# --owner-password-stdin reads the next stdin line when both stdin flags are given

# Stamp text (or an image with --image path.png) on pages 2-3; coordinates
# are PDF points, origin bottom-left. --color accepts "r,g,b" or "#RRGGBB".
razorpdf stamp book.pdf -o stamped.pdf --text "PAID" --page "2-3" \
  --x 400 --y 700 --font-size 36 --rotation 0 --opacity 0.6 \
  --color "#ff0000" --font Helvetica-Bold

# Overlay (or --under) the first page of a stamp PDF on every page
razorpdf watermark book.pdf -o watermarked.pdf --stamp logo.pdf [--under]

# List AcroForm fields, fill them from a JSON map, optionally flatten
razorpdf fields book.pdf
razorpdf fill-form book.pdf -o filled.pdf --values values.json [--flatten]
# values.json: {"FullName": "Ada Lovelace", "Subscribe": true}

# Redact-and-retype text: blank "DRAFT" in the text layer, paint over its
# bbox, and draw "FINAL" as real text at the original baseline.
# (--font-size overrides the fit-to-bbox size; --fill #RRGGBB recolors the box.
#  Matches spanning spans, in rotated runs, or too wide for their bbox are
#  reported in skipped/overflowed and left untouched.)
razorpdf replace-text book.pdf -o final.pdf --rule "DRAFT=>FINAL" [--page "1-3"]

# EXPERIMENTAL, VLM-dependent: render page 2 (requires pdftoppm/poppler
# on PATH; fails without it), ask an image-capable endpoint
# to redraw it, replace the page with the returned image, and add an
# invisible tesseract OCR layer when tesseract is on PATH.
razorpdf redraw book.pdf -o redrawn.pdf --page 2 --instruction "make the chart blue" \
  --vlm-url https://your-image-endpoint.example/v1/chat/completions \
  --vlm-model <image-model> --image-response [--no-ocr]
```

```python
import razorpdf

razorpdf.merge(["a.pdf", "b.pdf"], output="merged.pdf", bookmarks=True)
razorpdf.split("book.pdf", ranges="1-3,7", output="excerpt.pdf")
razorpdf.rotate("book.pdf", output="rotated.pdf", degrees=90, pages="1-2")
razorpdf.encrypt("book.pdf", output="locked.pdf", user_password=pw)
razorpdf.decrypt("locked.pdf", output="open.pdf", password=pw)
razorpdf.stamp("book.pdf", output="stamped.pdf", text="PAID", page="2-3",
               x=400, y=700, font_size=36, opacity=0.6, color=(1.0, 0.0, 0.0),
               font="Helvetica-Bold")
razorpdf.watermark("book.pdf", output="marked.pdf", stamp_pdf="logo.pdf", under=False)
razorpdf.form_fields("book.pdf")
razorpdf.fill_form("book.pdf", output="filled.pdf",
                   values={"FullName": "Ada Lovelace", "Subscribe": True},
                   flatten=False)  # flatten=True bakes widgets into page content; the returned report dict carries hidden_skipped/unflattenable name lists (see Limits)
razorpdf.replace_text("book.pdf", output="final.pdf", rules=["DRAFT=>FINAL"], page="1-3")
razorpdf.redraw_page("book.pdf", output="redrawn.pdf", page=2,
                     instruction="make the chart blue", vlm_url=url, vlm_model=model,
                     image_response=True)  # experimental; see Limits
```

MCP tools: `merge_pdfs` (`paths`, `output`, `bookmarks?`), `split_pdf`
(`path`, `ranges`, `output`, `rotate?`), `rotate_pdf_pages` (`path`,
`output`, `degrees`, `pages?`), `encrypt_pdf` (`path`, `output`,
`user_password`, `owner_password?`), `decrypt_pdf` (`path`, `output`,
`password`), `stamp_pdf` (`path`, `output`, `text?`/`image?`, `page?`,
`x?`, `y?`, `font_size?`, `rotation?`, `opacity?`, `color?`, `font?`,
`width?`, `height?`), `add_pdf_watermark` (`path`, `output`,
`stamp_pdf`, `under?`), `list_pdf_form_fields` (`path`), and
`fill_pdf_form` (`path`, `output`, `values`, `flatten?`),
`replace_pdf_text` (`path`, `output`, `rules`, `page?`, `font_size?`,
`fill?`, `text_color?`), and `redraw_pdf_page` (`path`, `output`, `page`,
`instruction`, `vlm_url?`, `vlm_model?`, `image_response?`, `ocr?`, `dpi?`).
Editing tools are annotated `readOnlyHint: false` / `destructiveHint: true`
(they create/overwrite the output file); `list_pdf_form_fields` is
read-only. `redraw_pdf_page` is the only editing tool marked
`openWorldHint: true` (like `parse_pdf`, it dials a caller-supplied URL).

Limits: cross-document links are not rewritten, annotations travel with
their page as-is, `split` drops the outline, and encrypted inputs must be
decrypted before editing unless they open with an empty user password.
Stamps write to the output path and never modify the input file —
unless the output path is the same file as the input, in which case
the input is overwritten. AcroForm filling covers
text/checkbox/radio/dropdown widgets (rich-text and custom-appearance
widgets are out of scope and get a regenerated simple appearance);
`flatten` fidelity is verified for simple widgets. With flattening
(`--flatten` / `flatten=True` / MCP `flatten`), the fill report —
on the CLI, MCP and Python surfaces alike — carries two name lists:
`hidden_skipped`, the fields whose widgets were Hidden/NoView and
were detached without being baked, and `unflattenable`, valued
visible widgets that could not be baked (degenerate rect, no page,
nothing drawable or regenerable, an appearance generated during
this run — by the fill itself or by flatten-time generation —
whose value has no WinAnsiEncoding byte, a valued field under
`/NeedAppearances` whose regeneration was refused, an
array/stream `/V` with no regenerable appearance, an appearance
that cannot be judged (undecodable, a nested undecodable form,
a content parse failure or panic, a cycle, or an exhausted walk
budget) on a valued text/dropdown field, or a password
field). Unflattenable
widgets are kept as live fields,
with `/AcroForm` retained for the survivors only (`/XFA` and
`/SigFlags` dropped, `/CO` filtered), instead of being dropped;
password fields are kept live rather than baked, so a stored
password is never printed as readable page text. An empty or
drawless appearance (no painting operator) is regenerated where
safe, `/NeedAppearances true` forces regeneration where safe
(subject to the limits below), and
widget-less value-only fields are removed with the AcroForm.
Flattening limits: an existing drawable appearance is baked as-is
even when its `/V` has no WinAnsiEncoding byte (the WinAnsi gate
applies only to appearances generated during this run — by the
fill itself or by flatten-time generation — and only to
text/dropdown fields; a widget kept by that gate loses its
generated `/AP`, so no `?` stream survives). For a valued
text/dropdown field an appearance that shows no value is
regenerated where safe: "shows a value" means a text-showing
operator carrying a non-whitespace string, a `Do` whose named
Form/Image XObject shows a value (a missing or border-only
XObject shows nothing), or an inline image. A whitespace-only
text `/V` counts as no display value in every path (from 0.4.11;
the value test, fill-time and flatten-time generation,
`/NeedAppearances` blanking and the multiline exemption share one
predicate, so a whitespace fill installs an empty appearance
instead of drawing — a character with no WinAnsi byte, such as
U+3000, never bakes as `?` — and under `/NeedAppearances` a
whitespace-only value blanks a stale value-showing appearance
exactly as an empty value does). `/NeedAppearances`
regeneration draws the value on one line (newlines become
spaces), except that a multiline/comb field with a value-showing
appearance keeps that appearance; an empty, absent or
whitespace-only value blanks only a stale appearance that
provably shows a value to draw-nothing and leaves
a decoration-only appearance (border/background) in place, and a
valued field whose regeneration is refused (a scalar with no
WinAnsiEncoding byte, or a non-scalar `/V` carrying a raw value)
is kept live and reported in `unflattenable` instead of baking
its stale appearance. An appearance that cannot be
judged — undecodable, a nested undecodable form, a content parse
failure or panic, a cycle, or an exhausted walk budget — is
never blanked and never judged empty: on an unvalued widget it is
kept as drawable and baked as-is (including under
`/NeedAppearances` with an empty value, where it is not blanked),
and on a valued text/dropdown
field it is kept live and reported in `unflattenable` with its
appearance preserved instead of being baked-and-dropped — unless
`/NeedAppearances` regeneration is safe for its value
(WinAnsi-representable, single-line), in which case the
appearance is regenerated from `/V` and the field is flattened
(the never-blanked guarantee is from 0.4.11; in 0.4.10 only a
top-level decompression failure was exempt): that covers a decode
panic
(a crafted inline image), a present `/Filter` that still cannot
be resolved after recursive, depth-capped resolution of indirect
`/Filter`/`/DecodeParms` entries, first-position Flate data that
does not inflate to usable output, and an invalid predictor row (a
zero-byte coded stream counts as empty). Signature fields carry
no display value: a hidden signature widget is detached without
being baked or reported (never listed in `hidden_skipped`), and
when the last signature field is flattened away the catalog
`/Perms` entry is dropped with it, so no flattened-away signature
dictionary stays reachable through the removed `/AcroForm` or
`/Perms`; a visible signature widget falls away like a
pushbutton. Both lists are empty when nothing was skipped
or kept, or when flatten is off.
`replace_text` is **bbox-based, not a layout rewrite**: it blanks the
matching text operators, paints the occurrence bbox, and retypes in
base-14 Helvetica at the original baseline (sized to fit, or your
`--font-size`); it does not reflow surrounding text, subset fonts, or
rewrite glyphs in place — matches spanning multiple spans, in
rotated/vertical runs, or overflowing their bbox are reported
(`skipped`/`overflowed`) and left untouched.
`redraw` is **experimental and VLM-dependent**: it needs an endpoint
that returns an image from chat completions (declare `--image-response`),
its output is whatever that model returns, and without tesseract on PATH
the redrawn page is image-only (the skip is reported, not hidden).
`redraw` also requires **`pdftoppm` (poppler) on PATH** to rasterize
the page before calling the endpoint: there is deliberately no
synthetic-canvas fallback, so without `pdftoppm` it fails with a typed
error naming `pdftoppm` and writes no output. The published Docker
image (`Dockerfile`: slim Debian runtime with only the `razorpdf`
binary copied in) does **not** include poppler — so `redraw` always
fails in the published container; install poppler (e.g. the
`poppler-utils` package) in your own image, or run `redraw` on the host.

## CLI Reference

| Command | Purpose |
| :--- | :--- |
| `razorpdf parse <pdf> [-o out.md] [--json out.json] [--vlm-url URL] [--mock-vlm] [--ocr <provider>]` | Hybrid parse to Markdown + grounded JSON chunks (`--ocr tesseract` resolves scanned pages offline; `--ocr none` disables OCR) |
| `razorpdf inspect <pdf>` | Per-page spans, vectors, lines, tables, $S(R)$ scores, and fallback regions |
| `razorpdf bench [--pages 400] [--json]` | Fast-path throughput benchmark on a synthetic multi-page document |
| `razorpdf schema <pdf> --schema <path\|json> [-o out.json]` | Structured extraction into a JSON Schema (per-field bbox provenance) |
| `razorpdf diff <old> <new> [--json] [-o out]` | Revision redline (Markdown) or structured block diff (JSON) |
| `razorpdf jsonl <pdf> [-o out.jsonl]` | Grounded chunks as newline-delimited JSON |
| `razorpdf mcp` (or `razorpdf --mcp`) | Start the MCP JSON-RPC 2.0 server over `stdio` |
| `razorpdf merge <pdf>... -o <out> [--bookmarks]` | Merge PDFs in order; prints a JSON report |
| `razorpdf split <pdf> <ranges> -o <out> [--rotate <deg>]` | Extract 1-based page ranges (e.g. `1-3,7,9-`); prints a JSON report |
| `razorpdf rotate <pdf> <degrees> -o <out> [--pages <ranges>]` | Rotate pages by 90/180/270 deg (1-based ranges); prints a JSON report |
| `razorpdf encrypt <pdf> -o <out> [--user-password-stdin] [--user-password <pw>] [--owner-password-stdin] [--owner-password <pw>]` | AES-256 encrypt; prints a JSON report (password never echoed). Precedence: stdin > flag > `RAZORPDF_USER_PASSWORD`/`RAZORPDF_OWNER_PASSWORD` (empty env = unset); a flag password is visible in the process list and warns |
| `razorpdf decrypt <pdf> -o <out> [--password-stdin] [--password <pw>]` | Decrypt; prints a JSON report (password never echoed). Precedence: stdin > flag > `RAZORPDF_PASSWORD` (empty env = unset); a flag password is visible in the process list and warns |
| `razorpdf stamp <pdf> -o <out> (--text <s>\|--image <png>) [--page <ranges>] [--x <pt>] [--y <pt>] [--font-size <pt>] [--rotation <deg>] [--opacity <0..1>] [--color <r,g,b\|#RRGGBB>] [--font <base14>] [--width <pt>] [--height <pt>]` | Stamp text or an image onto 1-based pages (PDF points, origin bottom-left); prints a JSON report |
| `razorpdf watermark <pdf> -o <out> --stamp <stamp.pdf> [--under]` | Overlay/underlay a one-page stamp PDF on every page; prints a JSON report |
| `razorpdf fields <pdf>` | List AcroForm fields as JSON (`name`, `type`, `value`, `page`, `bbox`) |
| `razorpdf fill-form <pdf> -o <out> --values <values.json> [--flatten]` | Fill AcroForm fields from a JSON string/boolean map; `--flatten` bakes widgets into page content and the JSON report carries `hidden_skipped`/`unflattenable` name lists (see Limits) |
| `razorpdf replace-text <pdf> -o <out> --rule "find=>replace" [--rule ...] [--page <ranges>] [--font-size <pt>] [--fill <color>] [--text-color <color>] [--json]` | Bbox redact-and-retype text matches (not a layout rewrite); prints `{output, replaced, overflowed, skipped}` |
| `razorpdf redraw <pdf> -o <out> --page <n> --instruction <text> [--vlm-url <url>] [--vlm-model <m>] [--image-response] [--no-ocr] [--dpi <n>]` | EXPERIMENTAL: replace one page with a VLM-redrawn image (image-response endpoint required; requires `pdftoppm`/poppler on PATH, fails without it) plus optional invisible tesseract OCR layer; prints a JSON report |

## Examples

Bordered invoice table recovered exactly (green box), text around it untouched:

![GST invoice: detected table beside extracted Markdown](docs/assets/before-after-invoice.png)

Rulings-free table under a rotated watermark — the watermark stays isolated in its own chunk and never merges into rows:

![Financial summary: borderless table and isolated watermark beside extracted Markdown](docs/assets/before-after-borderless.png)

Machine-readable outputs live in [`examples/`](examples/) (Markdown + grounded JSON for both invoices and Attention Table 1).

## Benchmarks

### Synthetic Fast-Path Throughput

Measured with `razorpdf bench` (400-page mixed two-column, single-column, and bordered-table paper, fast path, no VLM; median of 3 timed runs after 3 warmups) on an AMD EPYC 9354P (4 vCPU):

| Build | Pages/sec | ms/page | Extract | Full Assembly |
| :--- | ---: | ---: | ---: | ---: |
| **debug** | 2,219 | 0.45 | 152.4 ms | 180.3 ms |
| **release** | **16,720** | **0.06** | **11.4 ms** | **23.9 ms** |

*Reproduce:* `cargo run --release -p razorpdf -- bench`
*Criterion suite:* `cargo bench -p razorpdf-core --bench throughput`

### Wild Head-to-Head (Real PDFs, Python API)

`scripts/bench_wild.py` benchmarks `razorpdf.parse_file` (release bindings) against flat extractors (`pypdf`, `pdfminer.six`, `pymupdf`) and fellow Rust parsers (`rasgapdf`, `oxidize-pdf`) on `tests/wild/*.pdf` (median of 3 runs after 1 warmup on the same EPYC 9354P machine; `razorpdf 0.1.1`, `pypdf 6.21.4`, `pdfminer.six 20260107`, `pymupdf 2.0`, `rasgapdf 0.3.3`, `oxidize-pdf 0.23.1`):

| File | Pages | `razorpdf` | `pypdf` | `pdfminer.six` | `pymupdf` | `rasgapdf` | `oxidize` |
| :--- | ---: | :--- | :--- | :--- | :--- | :--- | :--- |
| `arxiv_attention_2col` | 15 | 90 ms (167 p/s) | 1,556 ms (10 p/s) | 1,635 ms (9 p/s) | 112 ms (134 p/s) | **16 ms (912 p/s)** | 258 ms (58 p/s) |
| `arxiv_deepseek_tables` | 86 | 189 ms (456 p/s) | 2,856 ms (30 p/s) | 4,389 ms (20 p/s) | 198 ms (434 p/s) | **97 ms (887 p/s)** | 228 ms (378 p/s) |
| `financial_borderless_watermark` | 1 | <1 ms (3,069 p/s) | 2 ms (525 p/s) | 5 ms (182 p/s) | 2 ms (517 p/s) | **0 ms (empty output)** | 0 ms (5,161 p/s) |
| `gst_tax_invoice` | 1 | <1 ms (2,840 p/s) | 4 ms (263 p/s) | 8 ms (120 p/s) | 2 ms (453 p/s) | **0 ms (empty output)** | 0 ms (5,017 p/s) |
| `mozilla_tracemonkey_2col` | 14 | 65 ms (214 p/s) | 1,049 ms (13 p/s) | 1,559 ms (9 p/s) | 70 ms (201 p/s) | **27 ms (510 p/s)** | 52 ms (271 p/s) |
| **TOTAL** | **117** | **345 ms (339 p/s)** | **5,467 ms (21 p/s)** | **7,598 ms (15 p/s)** | **384 ms (305 p/s)** | **141 ms (828 p/s)*** | **538 ms (218 p/s)** |

\* `rasgapdf` 0.3.3 is genuinely the fastest flat extractor on the files it reads — but it returned **empty output for both generated invoices** (verified with path and bytes input), so its TOTAL is flattered by two instant empties. Compare per-file, and see fidelity/structure below.

### Content Fidelity & Structure Check

| File | `razorpdf` | `pypdf` | `pdfminer.six` | `pymupdf` | `rasgapdf` | `oxidize` |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: |
| `gst_tax_invoice` | 5/5 | 5/5 | 5/5 | 5/5 | 0/5 (empty) | 5/5 |
| `arxiv_attention_2col` | 5/5 | 5/5 | 5/5 | 5/5 | 3/5 (miss: Table 1, O(n) | 5/5 |

| File | `razorpdf` rows | `pypdf` rows | `pdfminer` rows | `pymupdf` rows | `rasgapdf` rows | `oxidize` rows |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: |
| `gst_tax_invoice` | **3** | 0 | 0 | 0 | 0 | 0 |
| `arxiv_attention_2col` | **13** | 0 | 0 | 0 | 0 | 0 |

Five backends recover the marker phrases, but only `razorpdf` reconstructs the tables as structured Markdown grids (the 3-row GST invoice grid and Attention's Tables 1–3 plus author block) rather than flat text.

### Model Pipelines (Docling)

Heavy vision/layout pipelines trade latency for structure. On the two single-page files (`docling 2.145.0`, models cached, same machine):

| File | Pages | `razorpdf` | `docling` |
| :--- | ---: | :--- | :--- |
| `financial_borderless_watermark` | 1 | <1 ms | 1,566 ms (1 p/s) |
| `gst_tax_invoice` | 1 | <1 ms | 3,382 ms (0 p/s) |

Docling matches razorpdf on the GST invoice (5/5 markers, 3 table rows) — at ~3,400× the latency. That's the gap the hybrid design closes: geometry gives you the structure in microseconds, and the VLM bill only arrives for regions geometry can't solve.

*Reproduce:* `.venv/bin/python scripts/bench_wild.py` (after `maturin develop --release`). The corpus is gitignored — fetch it first per `tests/wild/README.md`; the script degrades gracefully on a partial corpus.

### v0.2.0 Validation Run

Re-ran on release bindings (`razorpdf 0.2.0`, `pypdf 6.21.4`, `pymupdf 2.1`) on an Intel i5-13420H (12 threads), partial corpus (3 fetched PDFs, 115 pages; the 2 generated invoices were not regenerated). Median of 3 runs after 1 warmup:

| File | Pages | `razorpdf` | `pypdf` | `pymupdf` |
| :--- | ---: | :--- | :--- | :--- |
| `arxiv_attention_2col` | 15 | 129 ms (116 p/s) | 948 ms (16 p/s) | 59 ms (255 p/s) |
| `arxiv_deepseek_tables` | 86 | 180 ms (477 p/s) | 1,752 ms (49 p/s) | 150 ms (574 p/s) |
| `mozilla_tracemonkey_2col` | 14 | 82 ms (171 p/s) | 592 ms (24 p/s) | 53 ms (262 p/s) |
| **TOTAL** | **115** | **391 ms (294 p/s)** | **3,291 ms (35 p/s)** | **262 ms (439 p/s)** |

Triage metrics from `scripts/bench_omnidoc.py` on the same corpus (offline, `NoVlmProvider` — flagged regions keep raw text): attention 3 tables / 573 chunks / 45 VLM regions (math-font clusters from the new `MathGlyphCluster` triage), deepseek 12 / 3,817 / 60, tracemonkey 0 / 890 / 32. `samples/invoice.pdf`: 2,200 p/s, 1 table, 6 chunks, 0 VLM regions. Fidelity 5/5 on Attention for all backends; structure 13 Markdown table rows for `razorpdf`, 0 for flat extractors.

*OmniDocBench-style harness:* `scripts/bench_omnidoc.py [PDF_DIR]` measures pages/sec, peak RSS, and table/chunk/VLM counts per file and writes `reports/omnidoc_scorecard.md`. With `<stem>.json` ground-truth sidecars (`{"text": ..., "tables": [...]}`), it also reports reading-order NED and table TEDS (Zhang-Shasha tree-edit similarity). `scripts/bench_omnidoc.py --selftest` validates the TEDS implementation without any PDFs.

## Triage Math

For each candidate region $R$, `crates/razorpdf-core/src/triage/scorer.rs` computes a visual complexity score $S(R)$:

$$S(R) = \min(1.0, 0.40 \cdot p_{\text{overlap}} + 0.35 \cdot p_{\text{tab\_entropy}} + 0.25 \cdot p_{\text{vector\_noise}})$$

* $p_{\text{overlap}}$: Share of spans touching a bounding-box overlap above `0.25` (*measured by span involvement so the ratio does not dilute on dense pages*).
* $p_{\text{tab\_entropy}}$: Set to `1.0` when $\ge 4$ consecutive $\ge 3$-island rows fail column bucketing (*jagged column counts or $x_0$ standard deviation above tolerance*).
* $p_{\text{vector\_noise}}$: Density of diagonal vector segments intersecting text spans.
* **Routing threshold:** Regions with $S(R) \ge 0.45$, scanned pages without text spans, and diagram clusters ($\ge 4$ vector segments) are padded, cropped to WebP, and sent to the configured VLM endpoint.
* **Font-anomaly floors (v0.2.0):** regions additionally force $S(R) \ge 0.75$ when span mojibake (U+FFFD/PUA/control fallout from corrupt CMaps) exceeds 8%, and $S(R) \ge 0.55$ for math-font/symbol clusters and sub/superscript baseline oscillations — routed as `CorruptedCMapOrMojibake` / `MathGlyphCluster`.
* **Deterministic math pre-pass (v0.3.0):** lines reconstructible to LaTeX at confidence $\ge 0.80$ (math glyphs, `_{}`/`^{}` baseline shifts, `\frac{}{}` bars) emit `$...$`/`$$...$$` directly and their `MathGlyphCluster` regions skip the VLM entirely.

## Project Structure

```text
razorpdf/
├── crates/
│   ├── razorpdf-core/            # Engine: extract -> geometry -> triage -> VLM -> emit
│   │   ├── benches/throughput.rs # Criterion pages/sec benchmark suite
│   │   └── examples/dump_fixtures.rs
│   ├── razorpdf-edit/        # Editing: merge / split / rotate / encrypt / decrypt, stamps, watermark, AcroForm fill, replace_text, redraw
│   ├── razorpdf/             # Binary: parse / inspect / bench / schema / diff / jsonl / mcp + all editing subcommands
│   └── razorpdf-py/              # PyO3 bindings: parse_file / to_markdown / search_chunks / render_citation / extract_schema / diff_pdfs / to_columnar_dict / to_jsonl / merge / split / rotate / encrypt / decrypt / stamp / watermark / form_fields / fill_form / replace_text / redraw_page (+ GIL release, .pyi stubs)
├── scripts/
│   ├── bench_wild.py             # Real-world PDF benchmark vs pypdf, pdfminer.six, pymupdf
│   └── bench_omnidoc.py          # OmniDocBench-style harness: throughput, RSS, NED, table TEDS
└── tests/wild/                   # Wild-PDF corpus (gitignored, refetchable — see README.md)
```

## Roadmap

* **Completed (Phases 1–6):** Core geometric extraction, recursive XY-cut layout engine, R-tree vector table reconstruction, $S(R)$ triage scorer, sub-page WebP VLM client, MCP `stdio` server, and PyO3 bindings.
* **Completed (v0.2.0):** Corrupt-CMap/math-glyph triage routing, hyperlink + AcroForm extraction, cross-page table/paragraph stitching, header-preserving token chunking with `page_spans` provenance, visual citation overlays, blake3 VLM response cache, 7-tool progressive-disclosure MCP server (TOC/BM25/page-range/region-render), expanded Python bindings, and the OmniDocBench-style benchmark harness.
* **Completed (v0.3.0):** Deterministic spatial JSON Schema extractor (AcroForm/inline/spatial/table tiers with bbox provenance), running header/footer stripper + footnote graph linker (`[^n]`), deterministic math-to-LaTeX reconstructor (`_{}`, `^{}`, `\frac{}{}`), columnar Arrow/Polars export + JSONL, structural PDF diff engine, 10-tool MCP server, `schema`/`diff`/`jsonl` CLI subcommands, 8-function Python API with PEP 561 stubs, and LaTeX-aware math triage.
* **Completed (v0.4.0):** `razorpdf-edit` crate — structural editing (merge/split/rotate/AES-256 encrypt-decrypt), imaging stamps + watermark, AcroForm list/fill/flatten, bbox `replace_text`, and experimental VLM `redraw_page`, each exposed on the CLI, as MCP tools (21 total), and in Python; offline tesseract OCR behind the VLM seam (`--ocr` / `RAZORPDF_OCR`).
* **Completed (v0.4.1):** Editing-correctness fixes — `merge` inherits page attributes, `split` drops removed-page references and undrawn shared `/XObject`s (other shared resource categories such as `/Pattern` are not pruned; `/XFA` datasets and nested shared resources were only pruned from 0.4.5), form value escaping and radio export matching, `flatten` appearance resources, Windows encryption, unique stamp resources, `replace_text` occurrence/width/MediaBox handling, `redraw_page` real-raster + returned-image OCR, MCP numeric args + panic isolation, and invalid `RAZORPDF_OCR` now errors everywhere.
* **Completed (v0.4.2):** Editing-correctness fixes — `split` drops removed-page AcroForm fields even when a widget lacks `/P` (`/XFA` values were only dropped from 0.4.5) and prunes undrawn `/XObject`s at the page level through shared `/Resources` (nested-form shared resources were only pruned from 0.4.5; with the guarantee scoped in the docs), `replace_text` paints with real glyph widths for fonts carrying `/Widths` and same-baseline matching (base-14 fallback faces, `Tz`, and `Tc`/`Tw` leaked from `q … Q` were only completed in 0.4.5), and `stamp`/`flatten` page-content wrapping avoids rewriting the original content streams for the indirect-`/Filter`, array-`/DecodeParms` and shared-stream shapes, falling back to separate `q`/`Q` streams instead (all unsafe shapes were generalised to separate streams in 0.4.5).
* **Completed (v0.4.3):** Editing-correctness fixes — `stamp`/`flatten` report the page-content expansion-budget error instead of silently succeeding, `flatten` writes one overlay stream per page and accepts reversed widget `/Rect` corners, Invisible (`/F 1`) widgets flatten as visible while genuinely hidden fields are reported in the Rust API (`hidden_skipped` on the CLI/MCP/Python surfaces from 0.4.5), non-breaking spaces survive form filling and unbalanced page content no longer affects stamping, indirect `/MediaBox` references resolve (indirect array elements agreed between extraction and editing only from 0.4.5), MCP `rotate_pdf_pages` accepts the singular `page` key, `redraw_page` replaces the page's `/Resources` (dropping the old `/Thumb` and `/PieceInfo` only from 0.4.5) and remaps annotations on rotated pages, and an empty `RAZORPDF_OCR` counts as unset.
* **Completed (v0.4.4):** Editing-hardening fixes — `stamp`/`watermark` return a typed error for cyclic or over-budget source `/Contents` (a cyclic target page was only covered from 0.4.5), over-large stamp image headers are refused before allocation, saves are atomic (symlink/permission semantics completed in 0.4.5), empty user/owner passwords are rejected at encryption and passwords can be given via stdin/env (precedence stdin > flag > env, with an empty env var counting as unset, settled in 0.4.5; `decrypt` has no empty-password check), `merge` keeps fillable fields from inputs with distinct form roots (same-root forms were only kept from 0.4.5), AcroForm classification honours pushbutton/radio-flag rules and duplicate text-field names fill every matching widget (duplicate-named radios only from 0.4.5), and CI runs the Python binding tests.
* **Completed (v0.4.5):** Editing-hardening fixes — `split` drops `/XFA` when pages are removed, prunes nested shared `/XObject`s per resource context (other shared categories such as `/Pattern` are not pruned), joins multi-stream `/Contents` and resolves indirect `/Filter`, and keeps Type-3 `/CharProcs` for kept pages; `replace_text` uses per-face base-14 AFM widths, honours `Tz` and `q`/`Q` text state, and clones shared content streams; overlay wrapping only rewrites provably safe streams (recompressed) and otherwise uses separate `q`/`Q` streams; content-expansion byte budgets and a guarded decode turn cyclic targets and crafted inline images into typed errors; atomic saves preserve symlinks/permissions and handle non-regular targets; `merge` renames colliding form roots, unions `/DR` fonts and drops `/XFA`/`SigFlags`; duplicate-named radios fill by group exports; indirect `/MediaBox` elements resolve in the edit crate; password precedence is stdin > flag > env with empty-env-as-unset and normalised-empty rejection at `encrypt`; `hidden_skipped` is reported on CLI/MCP/Python; `redraw_page` drops `/Thumb`/`PieceInfo`, detaches structure entries and remaps `/QuadPoints`; CI requires poppler; and overstated README/CHANGELOG claims are scoped to the shapes actually fixed.
* **Completed (v0.4.6):** `flatten` no longer silently drops a valued field whose appearance stream is empty — empty `/AP` is treated as missing and regenerated where safe (text/dropdown from `/V`, checked buttons from `/AS`/`/V`; empty `/Off` untouched); a valued visible widget that still cannot be drawn is kept as a live field with AcroForm retained and reported as `unflattenable`, now exposed beside `hidden_skipped` on the CLI, MCP and Python fill reports; widget-less value-only fields keep the flatten-removes-them contract.
* **Completed (v0.4.7):** Editing-hardening fixes closing the remaining review gaps in the 0.4.6 shapes — `split` keeps a resource context's `/XObject`s on ordinary decode failures instead of aborting (parser panics and byte-budget exhaustion still return typed errors), visits tiling patterns and soft-mask groups as resource contexts, and bounds the walk with one shared 64 MiB budget for Flate/ASCII85 inflation (`LZWDecode` chains still decode whole and are checked afterwards); edit saves are buffered with a checked flush; `merge` compares field names against earlier inputs only and keeps conflicting later `/DR` entries under fresh keys; `flatten` regenerates drawless appearances, keeps fields it cannot safely bake — generated appearances from non-WinAnsi values, array/stream-valued fields, password fields — live and reported as `unflattenable` (passwords are never baked as clear text), and scrubs `/XFA`/`SigFlags`/`CO` to the survivors; `replace_text` uses WinAnsi-keyed 256-entry base-14 widths, guarded content decode, same-page-repeat cloning and unselected-page isolation, and core extraction turns crafted inline-image parser panics into typed errors; `redraw_page` detaches MCR-only structure ties (typed error on structure-budget exhaustion), removes only the redrawn page's ParentTree key, and rotates annotation point lists on rotated pages.
* **Completed (v0.4.8):** Editing-hardening fixes closing the remaining review gaps in the 0.4.7 shapes — `split` only visits a tiling pattern when `scn`/`SCN` names it and a soft-mask group when `gs` selects it, charges page `/Contents` once against the shared 64 MiB walk budget and skips the walk when no reachable resource context holds an `/XObject` (the `/Pattern` category itself is still not pruned); `merge` reuses an identical `/DR` entry once rather than duplicating it (conflicting entries keep fresh keys, and appearance `/DA` references are not rewritten to them); `flatten` bakes an appearance stream that cannot be decoded as-is, applies the WinAnsi gate only to text/dropdown appearances generated during the same run, regenerates a decoration-only appearance for a valued text/dropdown field, exempts a multiline/comb value-showing appearance from `/NeedAppearances` regeneration, resolves indirect appearance `/Filter`/`/DecodeParms`, and detaches an invisible signature widget without baking or reporting it; `replace_text` uses the built-in encoding of a font with no `/Encoding` (StandardEncoding for the canonical text faces, Symbol/ZapfDingbats widths for those faces), fills the `multiply`/`divide` and Helvetica-Oblique ligature width gaps, prunes a shared-stream original left with no remaining referrer, and treats an unselected page whose `/Contents` cannot be expanded as sharing the stream; `redraw_page` passes only the `/Pg` tie to structure children (an MCR-only tie strips text keys only), counts structure depth in elements, depth-caps the ParentTree `/Kids` walk under the shared budget, strips `/ActualText`/`/Alt`/`/E`/`/T` from an element whose whole subtree belongs to the redrawn page, and rotates a FreeText annotation's `/CL` with its `/L` on rotated pages.
* **Completed (v0.4.9):** Editing-hardening fixes closing the remaining review gaps in the 0.4.8 shapes — `flatten` applies the WinAnsi gate to appearances generated by the same run's fill (a non-WinAnsi fill+flatten keeps the field live, reports it in `unflattenable` and strips the generated appearance), keeps a `/NeedAppearances` field whose regeneration is refused instead of baking its stale appearance, treats a whitespace-only string or a missing/border-only `Do` XObject as showing no value, resolves indirect appearance `/Filter`/`/DecodeParms` recursively (an unresolvable filter, corrupt first-position Flate data or an invalid predictor row counts as undecodable and bakes as-is), cannot resurrect a dropped field through a duplicate `/Fields` entry, never lists a hidden signature widget in `hidden_skipped`, and drops the catalog `/Perms` when the last signature field is flattened away; `merge` memoises `/DR` canonical keys per object across the whole merge under shared caps with unambiguous scalar encoding and cycle-counter memo taint, and compares candidates against the whole renamed `/DR` family before minting a fresh key; `split` checks its queued sets before cloning, keys inline font contexts deterministically, caps the worklist, and no longer repoints fonts inside a shared original inline-Type-3 `/Resources`; `replace_text` gates built-in Symbol/ZapfDingbats metrics on an exact normalised name match and gives `fraction` explicit per-face widths (278 Helvetica, 167 Times as shipped in 0.4.9; corrected in 0.4.10 to the Adobe base-14 AFM value 167 for every Helvetica and Times face); `redraw_page` strips structure text for a whole-subtree-redrawn ancestor, tied untyped elements and indirect ParentTree keys, and permutes a rotated annotation's `/RD` with its `/Rect` (in ISO 32000-2 Table 180 `[left top right bottom]` order from 0.4.10).
* **Completed (v0.4.10):** Editing-hardening fixes closing the remaining review gaps in the 0.4.9 shapes — `flatten` bounds its shows-value and `/Filter`-resolution walks in total steps (a self-referencing Form XObject or `/Filter` array terminates; from 0.4.11 every `Do` — missing names included — is charged, decoded bytes are charged, memoised forms are checked before charging, and a cycle or exhausted walk is unknown: never blanked, kept live + reported on a valued field and baked as-is on an unvalued one), inherits the enclosing stream's `/Resources` for a nested form that has none, treats an empty `/Filter []` as no filter, counts a whitespace-only text `/V` as empty in every path from 0.4.11 (fill installs an empty appearance, so WinAnsi-less whitespace never bakes as `?`), keeps a `/NeedAppearances` field with an array `/V` live with its appearance preserved, never blanks an undecodable appearance from 0.4.11, and judges a Flate stream that fails only its Adler-32 checksum from its recovered output; `split` shares inherited resource contexts and caches one `Arc` per distinct indirect `/Resources` object for the whole walk from 0.4.11, dedups queued streams by (stream id, context), prescan-keys inline font contexts, and clones a shared page `/Resources` before repointing inline Type-3 fonts whose own `/Resources` is separate, so two kept pages sharing it keep their glyph scans; `merge` keys `/DR` streams by a 16-byte coded-bytes digest charged once per distinct visit (expanded bytes charged on memo hits, exhaustion never memoised, memo-hit key copies charged and digest matches re-verified pairwise from 0.4.11) and names cycle ancestors by distance (`<cycle:{distance}>`); `replace_text` corrects `fraction` to the Adobe base-14 AFM 167 for every Helvetica and Times face and resolves `/SymbolMT` (with subset/style variants) to Symbol metrics and encoding; `redraw_page` permutes a rotated annotation's `/RD` in ISO 32000-2 Table 180 `[left top right bottom]` order.
* **Completed (v0.4.11):** Editing-hardening fixes closing the remaining review gaps in the 0.4.10 shapes — `flatten` bounds its field-value walk with a visited set and a 256-step budget (a cycle or exhausted budget counts as valued), uses one whitespace display predicate in every path (fill installs an empty appearance for a whitespace-only `/V`, so a WinAnsi-less character such as U+3000 never bakes as `?`), judges appearances three-state and blanks only a provably value-showing one (an unknown appearance — nested undecodable form, cycle, exhausted budget or parse failure — is never blanked: kept live and reported on a valued field, baked as-is on an unvalued one), charges every `Do` including missing names plus decoded bytes with the `/XObject` dictionary resolved once per stream and memoised forms checked before charging, and inherits the page `/Resources` for a top-level appearance that has none (the Adler-32 truncated-prefix judgement is unchanged); `split` caches one `Arc` per distinct indirect `/Resources` object for the whole pruning walk and pre-scan (a direct inline `/Resources` is still resolved fresh per stream, direct inline Type-3 font resources deduped by canonical key in the pre-scan) and repoints Type-3 fonts through indirect `/Font` dictionaries and form-owned `/Resources` on detached clones, so a removed page's glyph scan is pruned while kept pages' fonts survive; `merge` charges memo-hit `/DR` key copies to the shared byte budget and re-verifies digest matches by raw stream-byte comparison (exhaustion counts as not equal).
* **Completed (v0.4.12):** Editing-hardening fixes closing the remaining review gaps in the 0.4.11 shapes — `split` repoints its Type-3 glyphs in two passes over one old-to-new map (owners and pages in a keep-all context are skipped and keep their glyph scans; only `/Font` and its font dictionaries are followed, indirect dictionaries are cloned only when a font under them repoints and stay references, unchanged references are borrowed, and budget exhaustion is a typed error instead of leaving the unpruned original reachable; outside keep-all contexts the repoint reaches target clones, the page and every owner, including owners sharing the font's `/Resources` and fonts nested in another font's resources; pruned clones are cached by (resources id, sorted used-name set) and the reachable-font pre-scan keys inline Type-3 contexts by parent identity, font name and a shallow fingerprint with references never followed); `merge` borrows streams instead of cloning them for `/DR` verification, memoises already-verified reference pairs per merge, and charges a memo-hit key's length before cloning it; `flatten` memoises keyed forms — undecodable and over-budget forms as unknown — instead of re-inflating them on every `Do` (a failed byte charge spends the remaining budget and a spent budget stops `Do` expansion; forms inheriting through a direct `/Resources` dict are not memoised but remain step/byte-budget bounded), finds a `/Pages`-inherited `/Resources` for a top-level appearance by climbing `/Parent`, and builds the page map once per fill instead of re-walking the page tree per widget lookup (`widget_page_in` still scans the built map's values per widget; the Adler-32 truncated-prefix judgement is unchanged).
* **Planned:**
  * `pdfium` render backend (`--features pdfium`)
  * Exact token counting via vendored `tiktoken` ranks (currently opt-in download + heuristic fallback)
  * Local ONNX micro-tier for offline formula/table recognition

## Contributing

Contributions, bug reports, and benchmark additions are welcome! Feel free to open an issue or submit a pull request on [GitHub](https://github.com/shridhargsabat/razorpdf).

## License

Licensed under either of:

* Apache License, Version 2.0 ([LICENSE-APACHE](https://github.com/shridhargsabat/razorpdf/blob/main/LICENSE-APACHE) or [http://www.apache.org/licenses/LICENSE-2.0](http://www.apache.org/licenses/LICENSE-2.0))
* MIT license ([LICENSE](https://github.com/shridhargsabat/razorpdf/blob/main/LICENSE) or [http://opensource.org/licenses/MIT](http://opensource.org/licenses/MIT))

at your option.
